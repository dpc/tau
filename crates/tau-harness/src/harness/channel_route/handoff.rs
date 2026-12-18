//! Mirror only acknowledged adapter state. The adapter, not this catalog, owns
//! the socket.
use std::time::Duration;

use tau_proto::ObservationId;

use super::*;

#[derive(Clone)]
pub(super) struct Slot {
    /// Fresh native identity on this connection.
    descriptor: HandoffSlot,
    /// Exact main at advertisement.
    issuer: RouteEndpoint,
    /// Last adapter-confirmed revision.
    revision: u64,
    /// Current acknowledged delegation.
    pub(super) binding: Option<(HandoffBinding, RoutePurpose)>,
}
impl Slot {
    pub(super) fn involves(&self, id: &AgentId) -> bool {
        &self.issuer.member.agent == id
            || self
                .binding
                .as_ref()
                .is_some_and(|(b, _)| &b.target.member.agent == id)
    }
}

pub(super) struct Pending {
    /// Local explanation kept off the native control wire.
    purpose: Option<RoutePurpose>,
    /// Maximum time to wait for a local compare-and-transfer confirmation.
    deadline: Instant,
    /// Authenticated provider required for completion.
    source: ConnectionId,
    /// Exact compare-and-transfer instruction.
    invoke: HandoffInvoke,
    /// Main's pending route call.
    call: ToolCallId,
    /// Call's visible name.
    visible: ToolName,
    /// Original control operation, regardless of the adapter's response.
    display: ControlDisplay,
}

fn scoped(tool: &tau_proto::ToolSpec) -> bool {
    tool.tags.iter().any(|t| t.as_str() == "live-handoff")
}

impl ChannelRouting {
    /// An independently terminalized route call cannot adopt a late response.
    pub(super) fn forget_handoff_call(&mut self, call: &str) {
        self.transfers.retain(|_, p| {
            if p.call.as_str() != call {
                return true;
            }
            let r = &p.invoke.binding.slot.resource;
            if let Some(cat) = self.catalogs.get_mut(&p.source)
                && cat
                    .handoffs
                    .get(&r.locator)
                    .is_some_and(|s| s.descriptor.resource == *r)
            {
                cat.handoffs.remove(&r.locator);
            }
            false
        });
    }
}

impl Harness {
    /// Collect only exact live bindings, never inferred from a role or a saved
    /// prompt.
    fn worker_handoffs<'a>(&'a self, worker: &AgentId) -> impl Iterator<Item = &'a HandoffBinding> {
        let endpoint = (self.main_agent_id() != Some(worker))
            .then(|| self.route_endpoint(worker))
            .flatten();
        self.extensions
            .channel_routes
            .catalogs
            .iter()
            .flat_map(move |(source, cat)| {
                let endpoint = endpoint.clone();
                cat.handoffs.values().filter_map(move |s| {
                    let (b, _) = s.binding.as_ref()?;
                    (Some(&b.target) == endpoint.as_ref()
                        && self.handoff_authorized(source, &b.slot, &b.issuer)
                        && self.tool_identity_is_authorized(
                            &b.slot.scoped,
                            Some(&b.target.member.agent),
                        ))
                    .then_some(b)
                })
            })
    }

    /// Replace all role-wide declarations of scoped tools with exact per-worker
    /// selectors.
    pub(in crate::harness) fn project_handoff_tools(
        &self,
        worker: Option<&AgentId>,
        specs: &mut Vec<tau_proto::ToolSpec>,
    ) {
        specs.retain(|s| !scoped(s));
        let Some(worker) = worker.filter(|w| Some(*w) != self.main_agent_id()) else {
            return;
        };
        let mut by_tool = BTreeMap::<&str, Vec<String>>::new();
        for b in self.worker_handoffs(worker) {
            by_tool
                .entry(b.slot.scoped.as_str())
                .or_default()
                .push(b.selector());
        }
        for (name, mut selectors) in by_tool {
            let Some(provider) = self.tool_routing.registry.resolve_provider(name) else {
                continue;
            };
            let mut tool = provider.tool.clone();
            let Some(field) = tool
                .parameters
                .as_mut()
                .and_then(|p| p.pointer_mut("/properties/worker"))
            else {
                continue;
            };
            selectors.sort();
            *field = serde_json::json!({"type":"string","enum":selectors});
            specs.push(tool);
        }
    }

    /// Attach authority only to a current selected native provider and one
    /// exact call.
    pub(in crate::harness) fn native_invocation_binding(
        &self,
        worker: &AgentId,
        tool: &tau_proto::ToolSpec,
        args: &CborValue,
    ) -> Result<Option<Box<HandoffBinding>>, ()> {
        if !scoped(tool) {
            return Ok(None);
        }
        let selector = tau_proto::cbor_text_field(args, "worker").ok_or(())?;
        self.worker_handoffs(worker)
            .find(|b| b.slot.scoped == tool.name && b.selector() == selector)
            .cloned()
            .map(Box::new)
            .map(Some)
            .ok_or(())
    }

    fn handoff_authorized(
        &self,
        source: &ConnectionId,
        slot: &HandoffSlot,
        issuer: &RouteEndpoint,
    ) -> bool {
        if self.ui_runtime.shutdown_requested
            || self.session_runtime.shutdown_published
            || self.extensions.channel_routes.session
                != Some(self.session_runtime.current_session_generation)
            || !self.agent_runtime.agent_registry.roster_valid
            || self.main_agent_id() != Some(&issuer.member.agent)
            || !self.main_agent_is_eligible(&issuer.member.agent)
            || self.route_endpoint(&issuer.member.agent).as_ref() != Some(issuer)
        {
            return false;
        }
        let registry = &self.tool_routing.registry;
        let Some(native) = registry.resolve_provider(slot.backing.as_str()) else {
            return false;
        };
        &native.connection_id == source
            && !scoped(&native.tool)
            && self
                .resolve_enabled_tool_spec_for_agent(
                    self.tool_model_visible_name(&native.tool),
                    &issuer.member.agent,
                )
                .is_some_and(|s| s.name == slot.backing)
            && registry
                .resolve_provider(slot.scoped.as_str())
                .is_some_and(|p| {
                    &p.connection_id == source && scoped(&p.tool) && p.tool.provider_scope.is_none()
                })
    }

    pub(super) fn handoff_request(
        &mut self,
        source: &ConnectionId,
        instance: &tau_proto::ExtensionName,
        req: &HandoffRequest,
    ) -> ChannelRouteOutcome {
        let result = if !self
            .runtime_io
            .bus
            .protocol_version(source)
            .is_some_and(tau_proto::ProtocolVersion::supports_live_handoff)
        {
            Err("live handoff requires protocol 29.19")
        } else {
            match req {
                HandoffRequest::Advertise { slot } => {
                    self.advertise_handoff(source, instance, slot)
                }
                HandoffRequest::Retire { resource } => {
                    self.abandon_handoffs(|p| {
                        &p.source == source && &p.invoke.binding.slot.resource == resource
                    });
                    if let Some(cat) = self.extensions.channel_routes.catalogs.get_mut(source)
                        && cat
                            .handoffs
                            .get(&resource.locator)
                            .is_some_and(|s| s.descriptor.resource == *resource)
                    {
                        cat.handoffs.remove(&resource.locator);
                    }
                    Ok(())
                }
                HandoffRequest::Finish { attempt, error } => {
                    self.finish_handoff(source, *attempt, error.clone())
                }
            }
        };
        result.map_or_else(
            |e| ChannelRouteOutcome::Rejected { reason: e.into() },
            |()| ChannelRouteOutcome::Updated,
        )
    }

    fn advertise_handoff(
        &mut self,
        source: &ConnectionId,
        instance: &tau_proto::ExtensionName,
        slot: &HandoffSlot,
    ) -> Result<(), &'static str> {
        let r = &slot.resource;
        let issuer = self
            .route_endpoint(&r.ordinary)
            .ok_or("issuer unavailable")?;
        if r.locator.instance() != instance.as_str()
            || !matches!(r.scope.lifetime(), RouteLifetime::Live { incarnation }
                if r.locator.segments().last().is_some_and(|(kind,nonce)|kind.is_none() && &nonce==incarnation))
            || slot.alias.is_empty()
            || slot.alias.len() > 256
            || slot.alias.chars().any(char::is_control)
            || !self.handoff_authorized(source, slot, &issuer)
        {
            return Err("invalid native handoff advertisement");
        }
        let cat = self
            .extensions
            .channel_routes
            .catalogs
            .entry(source.clone())
            .or_default();
        if cat.handoffs.len() >= 256
            || cat.resources.contains_key(&r.locator)
            || cat.handoffs.contains_key(&r.locator)
            || cat
                .handoffs
                .values()
                .any(|s| s.descriptor.resource.scope == r.scope)
        {
            return Err("native handoff slot duplicated or catalog full");
        }
        cat.handoffs.insert(
            r.locator.clone(),
            Slot {
                descriptor: slot.clone(),
                issuer,
                revision: 0,
                binding: None,
            },
        );
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn try_handoff_control(
        &mut self,
        owner: &RouteEndpoint,
        call: &AgentToolCall,
        visible: &ToolName,
        op: &str,
        source: Option<&str>,
        target: Option<&str>,
        generation: Option<&str>,
        purpose: Option<&RoutePurpose>,
        display: &ControlDisplay,
    ) -> Option<Result<(), &'static str>> {
        let (conn, slot) =
            self.extensions
                .channel_routes
                .catalogs
                .iter()
                .find_map(|(c, cat)| {
                    let s = match (op, source, target, generation) {
                        ("assign", Some(src), Some(_), None) => {
                            cat.handoffs.get(&src.parse::<RouteLocator>().ok()?)
                        }
                        ("clear", None, None, Some(g)) => cat.handoffs.values().find(|s| {
                            s.binding
                                .as_ref()
                                .is_some_and(|(b, _)| b.generation.to_string() == g)
                        }),
                        _ => None,
                    }?;
                    Some((c.clone(), s.clone()))
                })?;
        Some((|| {
            if &slot.issuer != owner || !self.handoff_authorized(&conn, &slot.descriptor, owner) {
                return Err("main's native handoff capability unavailable");
            }
            if self.extensions.channel_routes.transfers.values().any(|p| {
                p.source == conn && p.invoke.binding.slot.resource == slot.descriptor.resource
            }) {
                return Err("handoff control pending");
            }
            let binding = match (target, &slot.binding) {
                (Some(target), None) => {
                    let id = AgentId::parse_reference(target).map_err(|_| "invalid worker")?;
                    let endpoint = self
                        .route_endpoint(&id)
                        .filter(|e| e != owner)
                        .ok_or("worker unavailable")?;
                    HandoffBinding {
                        slot: slot.descriptor.clone(),
                        revision: slot.revision,
                        issuer: owner.clone(),
                        target: endpoint,
                        generation: ObservationId::random(),
                    }
                }
                (None, Some((b, _))) => b.clone(),
                _ => return Err("native slot already assigned"),
            };
            let invoke = HandoffInvoke {
                session_id: self.session_runtime.current_session_id.clone(),
                attempt: ObservationId::random(),
                binding,
                reclaim: target.is_none(),
            };
            let delivered = self
                .runtime_io
                .bus
                .send_to(
                    &conn,
                    None,
                    HarnessOutputMessage::HandoffInvoke(Box::new(invoke.clone())),
                )
                .is_ok_and(|r| r.delivered_to.contains(&conn));
            if !delivered {
                return Err("native control unavailable");
            }
            self.extensions.channel_routes.transfers.insert(
                invoke.attempt,
                Pending {
                    purpose: purpose.cloned(),
                    deadline: Instant::now() + Duration::from_secs(30),
                    source: conn,
                    invoke,
                    call: call.id.clone(),
                    visible: visible.clone(),
                    display: display.clone(),
                },
            );
            Ok(())
        })())
    }

    fn finish_handoff(
        &mut self,
        source: &ConnectionId,
        attempt: ObservationId,
        error: Option<String>,
    ) -> Result<(), &'static str> {
        let transfers = &mut self.extensions.channel_routes.transfers;
        if transfers.get(&attempt).is_none_or(|p| &p.source != source) {
            return Err("unknown native control");
        }
        let p = transfers.remove(&attempt).expect("checked above");
        let mut b = p.invoke.binding;
        let still_current = self.handoff_authorized(source, &b.slot, &b.issuer)
            && self.route_endpoint(&b.target.member.agent).as_ref() == Some(&b.target);
        let mut slots = self
            .extensions
            .channel_routes
            .catalogs
            .get_mut(source)
            .map(|c| &mut c.handoffs);
        // Even if the caller vanished during the round trip, a successful
        // native transition consumed its revision. Never keep the
        // pre-transition mirror.
        if error.is_none()
            && !still_current
            && let Some(slots) = slots.as_mut()
            && slots.get(&b.slot.resource.locator).is_some_and(|s| {
                s.descriptor == b.slot && s.issuer == b.issuer && s.revision == b.revision
            })
        {
            slots.remove(&b.slot.resource.locator);
        }
        let slot = slots
            .and_then(|s| s.get_mut(&b.slot.resource.locator))
            .filter(|s| s.descriptor == b.slot && s.issuer == b.issuer && s.revision == b.revision);
        let adopted = error.is_some() || (slot.is_some() && still_current);
        let reason = match (error, slot) {
            (Some(error), _) => error,
            (None, Some(s)) if still_current => {
                s.revision = s
                    .revision
                    .checked_add(1)
                    .expect("adapter confirmed a revision increment");
                b.revision = s.revision;
                let old = s.binding.take().map(|(b, p)| Forwarding::native(&b, &p));
                s.binding = p.purpose.map(|purpose| (b.clone(), purpose));
                let new = s.binding.as_ref().map(|(b, p)| Forwarding::native(b, p));
                self.notify_route_change(
                    old,
                    new,
                    true,
                    (p.call, p.visible, tau_proto::ToolType::Function),
                    p.display,
                );
                return Ok(());
            }
            (None, _) => "native control no longer current; inspect slot, do not replay".into(),
        };
        if self.live_internal_call_owner(&p.call, "route") == Some(&b.issuer.member.agent) {
            let display = p.display.finished(None, Some(&reason));
            self.finish_harness_owned_tool_with_display_error(
                &b.issuer.member.agent,
                p.call,
                p.visible,
                tau_proto::ToolType::Function,
                reason,
                None,
                Some(display),
            );
        }
        adopted
            .then_some(())
            .ok_or("native confirmation not adopted")
    }

    /// Report loss of an in-flight control, independently of the ACP prompt
    /// lifecycle.
    fn abandon_handoffs(&mut self, affected: impl Fn(&Pending) -> bool) {
        let attempts = self
            .extensions
            .channel_routes
            .transfers
            .iter()
            .filter(|(_, p)| affected(p))
            .map(|(id, p)| {
                (
                    *id,
                    p.source.clone(),
                    p.invoke.binding.slot.resource.clone(),
                )
            })
            .collect::<Vec<_>>();
        for (id, source, resource) in attempts {
            if let Some(cat) = self.extensions.channel_routes.catalogs.get_mut(&source)
                && cat
                    .handoffs
                    .get(&resource.locator)
                    .is_some_and(|s| s.descriptor.resource == resource)
            {
                cat.handoffs.remove(&resource.locator);
            }
            let _ = self.finish_handoff(
                &source,
                id,
                Some("native control outcome unknown; do not replay".into()),
            );
        }
    }

    pub(in crate::harness) fn next_handoff_deadline(&self) -> Option<Instant> {
        self.extensions
            .channel_routes
            .transfers
            .values()
            .map(|p| p.deadline)
            .min()
    }

    pub(in crate::harness) fn expire_handoffs(&mut self, deadline: Instant) {
        self.abandon_handoffs(|p| p.deadline <= deadline);
    }

    pub(super) fn has_pending_handoff(&self, id: &AgentId) -> bool {
        self.extensions.channel_routes.transfers.values().any(|p| {
            &p.invoke.binding.issuer.member.agent == id
                || &p.invoke.binding.target.member.agent == id
        })
    }

    pub(in crate::harness) fn retire_agent_routes(&mut self, id: &AgentId) {
        self.abandon_handoffs(|p| {
            &p.invoke.binding.issuer.member.agent == id
                || &p.invoke.binding.target.member.agent == id
        });
        self.extensions.channel_routes.unload(id);
    }

    pub(in crate::harness) fn fail_handoffs_on_disconnect(&mut self, source: &ConnectionId) {
        let ids = self
            .extensions
            .channel_routes
            .transfers
            .iter()
            .filter_map(|(id, p)| (&p.source == source).then_some(*id))
            .collect::<Vec<_>>();
        for id in ids {
            let _ = self.finish_handoff(
                source,
                id,
                Some("native transport lost; do not replay".into()),
            );
        }
    }
}
