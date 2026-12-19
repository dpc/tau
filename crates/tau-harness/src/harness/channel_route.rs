//! Admission and loaded-recipient selection for opt-in configured bridges.

use std::collections::{BTreeMap, HashMap};
use std::time::Instant;

use tau_proto::channel_route::*;

use super::*;

mod draft;
pub(super) use draft::DraftCompletion;
mod cli;
use cli::CliForward;
mod control;
mod current;
mod display;
pub(super) use display::ControlDisplay;
mod forwarding;
pub(super) use forwarding::Forwarding;
mod notice;
mod stats;
mod transition;
pub(super) use notice::NoticeCompletion;
mod facts;
mod handoff;
pub(super) use facts::DirectedBasis;
mod outbound;
pub(super) use outbound::DirectMessage;
mod reconciliation;
pub(super) use reconciliation::SelectionAuthority;

/// Two forms of local route delivery share one worker receipt.
pub(crate) enum WorkerReceive {
    /// Policy already committed; its worker receipt is pending.
    Notice(Box<NoticeCompletion>),
    /// One-shot handoff commits only with this receive.
    Cli(Box<CliForward>),
}

impl WorkerReceive {
    pub(super) fn is_current(&self, h: &Harness) -> bool {
        match self {
            Self::Notice(n) => n.recipient_is_current(h),
            Self::Cli(n) => n.is_current(h),
        }
    }

    pub(super) fn finish(self, h: &mut Harness, error: Option<&str>) {
        match self {
            Self::Notice(n) => h.finish_route_notice(*n, error),
            Self::Cli(n) => h.finish_cli_forward(*n, error),
        }
    }
}

/// Parse a peer route source with an optional exact sender.
pub(super) fn parse_peer_source(
    source: &str,
) -> Result<(tau_proto::SessionId, Option<AgentId>), &'static str> {
    let source = source
        .strip_prefix('&')
        .ok_or("peer source must start with &")?;
    let (peer, actor) = match source.split_once("/@") {
        None => (source, None),
        Some((peer, actor)) => (
            peer,
            Some(AgentId::parse(actor).map_err(|_| "invalid peer sender")?),
        ),
    };
    Ok((
        tau_proto::SessionId::parse(peer).map_err(|_| "invalid peer session")?,
        actor,
    ))
}

/// Only actual intake accounts denials. Display-only checks are silent.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SelectionMode {
    Intake,
    Lookup,
    Advice,
}

/// All non-durable policy and resource advertisements for one bridge
/// connection.
#[derive(Default)]
struct BridgeCatalog {
    /// Observations of adapter-owned slots, isolated from generic route
    /// selection.
    handoffs: BTreeMap<RouteLocator, handoff::Slot>,
    /// Outstanding live receipts, retired with the connection or endpoint.
    bases: HashMap<tau_proto::ObservationId, facts::LiveBase>,
    /// Ephemeral native address descriptions, retired with their bridge.
    outbound: HashMap<tau_proto::ObservationId, outbound::Offer>,
    /// Current adapter-verified aliases and their exact resources.
    resources: BTreeMap<RouteLocator, RouteResource>,
    /// Assignments whose native incarnation expires at disconnect.
    live: BTreeMap<NativeScope, (RouteLocator, RouteAssignment)>,
}

/// Run-local state only. Stable policy lives in the session store.
#[derive(Default)]
pub(super) struct ChannelRouting {
    /// Fresh ingress by assignment generation.
    stats: stats::Stats,
    /// Bounded retry records for live changes absent from session history.
    failed_live_notes: std::collections::VecDeque<transition::Note>,
    /// Directed controls awaiting the adapter's atomic decision.
    transfers: HashMap<tau_proto::ObservationId, handoff::Pending>,
    /// Evidence for native creates in this session generation.
    evidence: reconciliation::Evidence,
    /// Current directed operations, fenced by exact source and call
    /// incarnation.
    attempts: HashMap<tau_proto::ObservationId, outbound::Attempt>,
    /// Current session binding; a fresh binding forgets every live proof.
    session: Option<SessionGeneration>,
    /// Fresh run-local identity fencing selection snapshots across cold resume.
    binding: Option<tau_proto::ObservationId>,
    /// Private state bound to actual configured runtime connections.
    catalogs: HashMap<ConnectionId, BridgeCatalog>,
    /// Last operator notice, so an unavailable worker cannot amplify external
    /// traffic.
    last_warning: Option<Instant>,
    /// At most one stable mutation awaiting ordinary publication disposition.
    pending: Option<control::PendingMutation>,
}
impl ChannelRouting {
    /// Expire state from an older session generation before serving requests.
    pub(super) fn bind(&mut self, session: SessionGeneration) {
        if self.session != Some(session) {
            *self = Self {
                session: Some(session),
                binding: Some(tau_proto::ObservationId::random()),
                ..Self::default()
            };
        }
    }
    /// Expire every resource and live assignment owned by this connection.
    pub(super) fn disconnect(&mut self, source: &ConnectionId) {
        self.catalogs.remove(source);
        self.evidence.disconnect(source);
    }
    pub(super) fn unload(&mut self, id: &AgentId) {
        self.evidence.unload(id);
        for catalog in self.catalogs.values_mut() {
            catalog.handoffs.retain(|_, s| !s.involves(id));
            catalog.bases.retain(|_, base| {
                &base.witness.endpoint.member.agent != id && &base.authority.member.agent != id
            });
        }
    }
    pub(super) fn finish_call(&mut self, call: &str) {
        self.forget_handoff_call(call);
        self.attempts.retain(|_, a| a.call.as_str() != call);
    }
}

impl Harness {
    pub(super) fn route_endpoint(&self, id: &AgentId) -> Option<RouteEndpoint> {
        self.bridge_receiver_candidate(id, None)?;
        let creation = self
            .session_runtime
            .agent_store
            .loaded_agent_creation_record(id)?
            .observation_id;
        let loaded_generation = self
            .agent_runtime
            .agent_registry
            .agents
            .get(id)?
            .identity
            .runtime_incarnation;
        Some(RouteEndpoint {
            route_origin: None,
            binding: self.extensions.channel_routes.binding?,
            member: RouteMember {
                agent: id.clone(),
                creation,
            },
            loaded_generation,
        })
    }

    /// Service roles survive quiet conversations, even on a live-only route.
    pub(super) fn owns_channel_route(&self, id: &AgentId) -> bool {
        let assigned = |a: &RouteAssignment| &a.target.agent == id || &a.issuer.agent == id;
        let routes = &self.extensions.channel_routes;
        self.stable_routes()
            .iter()
            .filter_map(|r| r.assignment.as_ref())
            .any(assigned)
            || routes.catalogs.values().any(|cat| {
                cat.live.values().any(|(_, a)| assigned(a))
                    || cat.handoffs.values().any(|slot| slot.involves(id))
                    || cat.resources.values().any(|r| &r.ordinary == id)
            })
            || routes
                .pending
                .as_ref()
                .and_then(|p| p.target.as_ref())
                .is_some_and(|target| &target.member.agent == id)
            || self.has_pending_handoff(id)
    }

    fn stable_routes(&self) -> &[SessionChannelRouteChanged] {
        self.session_runtime
            .store
            .session(self.session_runtime.current_session_id.as_str())
            .map_or(&[], |s| s.channel_routes())
    }

    /// Handle a negotiated private request only on its original connection.
    pub(super) fn handle_channel_route(
        &mut self,
        source: &ConnectionId,
        req: ChannelRouteRequest,
        admission: &ExtensionFrameAdmission,
    ) {
        if !self
            .runtime_io
            .bus
            .protocol_version(source)
            .is_some_and(|v| v.supports_channel_routes())
        {
            return;
        }
        let outcome = match self.route_request_instance(source, &req, admission) {
            Err(reason) => ChannelRouteOutcome::Rejected {
                reason: reason.into(),
            },
            Ok(instance) => {
                self.extensions
                    .channel_routes
                    .bind(admission.session_generation);
                if matches!(
                    &req.operation,
                    ChannelRouteOperation::PublishMutation { .. }
                        | ChannelRouteOperation::PublishSent { .. }
                        | ChannelRouteOperation::RetireBase { .. }
                ) {
                    self.start_directed_fact(source, req, admission, &instance);
                    return;
                }
                self.channel_route_operation(source, &req, instance)
            }
        };
        self.send_route_outcome(source, req.request_id, outcome);
    }

    pub(in crate::harness) fn send_route_outcome(
        &mut self,
        source: &ConnectionId,
        request_id: String,
        outcome: ChannelRouteOutcome,
    ) {
        let _ = self.runtime_io.bus.send_to(
            source,
            None,
            HarnessOutputMessage::ChannelRouteResult(Box::new(ChannelRouteResult {
                request_id,
                outcome,
            })),
        );
    }

    fn route_request_instance(
        &self,
        source: &ConnectionId,
        req: &ChannelRouteRequest,
        admission: &ExtensionFrameAdmission,
    ) -> Result<tau_proto::ExtensionName, &'static str> {
        if !self.extension_frame_admission_is_current(admission)
            || self.ui_runtime.shutdown_requested
            || self.session_runtime.shutdown_published
            || self.session_runtime.current_session_id != req.session_id
            || req.request_id.is_empty()
            || 128 < req.request_id.len()
        {
            return Err("invalid route request or session");
        }
        let Some(entry) = self.extensions.entries.get(source).filter(|e| {
            e.state == ExtensionState::Ready
                && if matches!(req.operation, ChannelRouteOperation::Handoff { .. }) {
                    e.kind == tau_proto::ClientKind::Tool
                } else {
                    e.peer_capabilities
                        .contains(&tau_proto::PeerCapability::MessageBridge)
                }
        }) else {
            return Err("configured Ready message bridge required");
        };
        Ok(entry.name.clone())
    }

    fn channel_route_operation(
        &mut self,
        source: &ConnectionId,
        req: &ChannelRouteRequest,
        instance: tau_proto::ExtensionName,
    ) -> ChannelRouteOutcome {
        use ChannelRouteOperation as Op;
        use ChannelRouteOutcome as Out;
        let rejected = |reason: &str| Out::Rejected {
            reason: reason.into(),
        };
        let resource = match &req.operation {
            Op::Handoff { request } => return self.handoff_request(source, &instance, request),
            Op::PublishMutation { .. } | Op::PublishSent { .. } | Op::RetireBase { .. } => {
                unreachable!("directed publication dispatch")
            }
            Op::Outbound { request } => {
                if !self
                    .runtime_io
                    .bus
                    .protocol_version(source)
                    .is_some_and(tau_proto::ProtocolVersion::supports_outbound_dispatch)
                {
                    return rejected("outbound dispatch requires protocol 29.14");
                }
                return self.outbound_request(source, &instance, request);
            }
            Op::Advertise { resource }
            | Op::Withdraw { resource }
            | Op::Admit { resource, .. }
            | Op::Reconcile { resource, .. }
            | Op::SelectFresh { resource } => resource,
        };
        if resource.locator.instance() != instance.as_str() {
            return rejected("wrong configured bridge instance");
        }
        if let Op::Withdraw { resource } = &req.operation {
            if let Some(cat) = self.extensions.channel_routes.catalogs.get_mut(source)
                && cat.resources.get(&resource.locator) == Some(resource)
            {
                cat.resources.remove(&resource.locator);
                if !cat.resources.values().any(|r| r.scope == resource.scope) {
                    cat.live.remove(&resource.scope);
                }
            }
            return Out::Updated;
        }
        if !self.session_runtime.turn_state.is_idle()
            || !self.agent_runtime.agent_registry.roster_valid
        {
            return Out::Unknown;
        }
        if matches!(req.operation, Op::SelectFresh { .. }) {
            let mut selection = self.select_fresh_channel(source, &instance, resource);
            if let Out::Ordinary { endpoint, .. } = &mut selection {
                endpoint.route_origin = self
                    .route_origin(source, resource, &endpoint.member)
                    .map(Box::new);
            }
            return selection;
        }
        if let Op::Admit { occurrence, .. } = &req.operation {
            if !self
                .runtime_io
                .bus
                .protocol_version(source)
                .is_some_and(tau_proto::ProtocolVersion::supports_native_admission)
            {
                return rejected("native admission requires protocol 29.42");
            }
            return self.reconcile_occurrence(source, &instance, resource, occurrence, true);
        }
        if let Op::Reconcile { occurrence, .. } = &req.operation {
            if !self
                .runtime_io
                .bus
                .protocol_version(source)
                .is_some_and(tau_proto::ProtocolVersion::supports_native_reconciliation)
            {
                return rejected("native reconciliation requires protocol 29.42");
            }
            return self.reconcile_occurrence(source, &instance, resource, occurrence, false);
        }
        if self.main_agent_id() != Some(&resource.ordinary)
            || self.route_endpoint(&resource.ordinary).is_none()
        {
            return rejected("assignment resources require a loaded ordinary canonical main");
        }
        let cat = self
            .extensions
            .channel_routes
            .catalogs
            .entry(source.clone())
            .or_default();
        if cat.handoffs.contains_key(&resource.locator) {
            return rejected("locator belongs to a native handoff slot");
        }
        if 256 <= cat.resources.len() && !cat.resources.contains_key(&resource.locator) {
            return rejected("route catalog limit reached");
        }
        if let Some(old) = cat
            .resources
            .insert(resource.locator.clone(), resource.clone())
            && old.scope != resource.scope
            && !cat.resources.values().any(|r| r.scope == old.scope)
        {
            cat.live.remove(&old.scope);
        }
        Out::Updated
    }

    /// The active rule is selected independently of target eligibility. An
    /// inactive child must never redirect the message to a parent or the
    /// ordinary receiver.
    fn select_fresh_channel(
        &mut self,
        source: &ConnectionId,
        instance: &tau_proto::ExtensionName,
        resource: &RouteResource,
    ) -> ChannelRouteOutcome {
        self.select_native_channel(source, instance, resource, SelectionMode::Lookup)
    }

    fn select_native_channel(
        &mut self,
        source: &ConnectionId,
        instance: &tau_proto::ExtensionName,
        resource: &RouteResource,
        mode: SelectionMode,
    ) -> ChannelRouteOutcome {
        use ChannelRouteOutcome as Out;
        let stable = self
            .stable_routes()
            .iter()
            .filter(|r| &r.instance == instance)
            .filter_map(|r| Some((&r.scope, r.assignment.as_ref()?)));
        let live = self
            .extensions
            .channel_routes
            .catalogs
            .get(source)
            .into_iter()
            .flat_map(|c| c.live.iter().map(|(s, (_, a))| (s, a)));
        let selected = stable
            .chain(live)
            .filter(|(scope, _)| scope.covers_in_same_bridge(&resource.scope))
            .max_by_key(|(s, _)| s.depth());
        let ordinary = self.route_endpoint(&resource.ordinary);
        let Some((_, a)) = selected else {
            return ordinary.map_or(Out::Unknown, |endpoint| Out::Ordinary {
                endpoint,
                connection: source.clone(),
            });
        };
        let generation = a.generation;
        if self.main_agent_id() == Some(&resource.ordinary)
            && self.main_agent_is_eligible(&resource.ordinary)
            && let Some(issuer) = ordinary.filter(|e| e.member == a.issuer)
            && let Some(target) = self
                .route_endpoint(&a.target.agent)
                .filter(|e| e.member == a.target)
        {
            if a.denies_inbound() {
                if mode != SelectionMode::Intake {
                    return Out::Inactive;
                }
                self.record_route_hit(generation);
                return Out::Denied;
            }
            return Out::Assigned {
                connection: source.clone(),
                issuer,
                target,
                generation,
            };
        }
        if mode == SelectionMode::Advice {
            return Out::Inactive;
        }
        let now = Instant::now();
        if self
            .extensions
            .channel_routes
            .last_warning
            .is_none_or(|t| now.duration_since(t).as_secs() >= 30)
        {
            self.extensions.channel_routes.last_warning = Some(now);
            self.emit_info_important(&format!("Channel route {generation} is inactive: target or ordinary main unavailable. No input was redirected."));
        }
        Out::Inactive
    }
}
