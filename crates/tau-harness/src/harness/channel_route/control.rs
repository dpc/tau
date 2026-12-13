//! Canonical-main control operations. Durable mutation finishes only after
//! publication.
use super::*;

/// Authorized mutation held until its protected event reaches the publication
/// cut.
pub(super) struct PendingMutation {
    /// Session admission generation at the time of authorization.
    generation: SessionGeneration,
    /// Exact proposed fact, kept off the wire until validated at commit.
    change: SessionChannelRouteChanged,
    /// Loaded incarnation of the actual calling canonical main.
    owner: RouteEndpoint,
    /// Displaced policy, retained until the mutation commits.
    old: Option<Forwarding>,
    /// Loaded worker at assign time, absent when clearing an existing rule.
    target: Option<RouteEndpoint>,
    /// Exact current catalog binding; only assignment requires it.
    resource: Option<(ConnectionId, RouteResource)>,
    /// Exact original sender, which may be narrower than the assignment.
    current_resource: Option<RouteResource>,
    /// Original live tool call to settle after the control journal admits the
    /// change.
    call: (ToolCallId, ToolName, tau_proto::ToolType),
}

impl Harness {
    pub(in crate::harness) fn list_channel_routes(&self, now: Instant) -> CborValue {
        let mut resources = Vec::new();
        let mut assignments = self
            .forwardings()
            .map(|f| {
                let mut row = f.row();
                if !f.denied {
                    if !f.assignment.denies_inbound() {
                        row["operation"] = "forward".into();
                    }
                    if f.counts_ingress() {
                        row["stats"] = self
                            .extensions
                            .channel_routes
                            .stats
                            .snapshot(f.assignment.generation, now);
                    }
                }
                row
            })
            .collect::<Vec<_>>();
        for cat in self.extensions.channel_routes.catalogs.values() {
            resources.extend(
                cat.handoffs
                    .keys()
                    .chain(cat.resources.keys())
                    .map(RouteLocator::as_str),
            );
        }
        resources.sort_unstable();
        assignments.sort_by_cached_key(|r| (r["source"].to_string(), r["generation"].to_string()));
        tau_proto::json_to_cbor(
            &serde_json::json!({"resources":resources,"assignments":assignments}),
        )
    }

    /// Dispatch from a validated, model-agent-owned internal tool start.
    pub(crate) fn channel_route_control(
        &mut self,
        caller: &AgentId,
        call: &AgentToolCall,
        visible: ToolName,
    ) {
        let result = self.start_route_control(caller, call, visible.clone());
        match result {
            Ok(Some(value)) => self.finish_harness_owned_tool_with_cbor_result(
                caller,
                call.id.clone(),
                visible,
                call.tool_type,
                value,
                None,
            ),
            Ok(None) => {}
            Err(reason) => self.finish_harness_owned_tool_with_error(
                caller,
                call.id.clone(),
                visible,
                call.tool_type,
                reason.to_owned(),
                None,
            ),
        }
    }

    fn start_route_control(
        &mut self,
        caller: &AgentId,
        call: &AgentToolCall,
        visible: ToolName,
    ) -> Result<Option<CborValue>, &'static str> {
        let args = &call.arguments;
        let op = match tau_proto::cbor_field(args, "operation") {
            None => "list".to_owned(),
            Some(CborValue::Text(op)) => op.clone(),
            _ => return Err("invalid operation"),
        };
        let retry = op == "forward" && tau_proto::cbor_field(args, "generation").is_some();
        for key in ["generation", "target"] {
            if tau_proto::cbor_field(args, key).is_some_and(|v| !matches!(v, CborValue::Text(_))) {
                return Err("generation and target must be strings");
            }
        }
        let native_deny = op == "deny"
            && tau_proto::cbor_text_field(args, "source").is_some_and(|s| !s.starts_with('&'));
        if (native_deny || op == "delete") && tau_proto::cbor_field(args, "target").is_some() {
            return Err("native deny and delete take no target");
        }
        let purpose = match (
            if retry { "retry" } else { op.as_str() },
            tau_proto::cbor_field(args, "purpose"),
        ) {
            ("assign" | "forward" | "deny", Some(CborValue::Text(text))) => {
                Some(RoutePurpose::try_from(text.clone())?)
            }
            ("deny", None) if tau_proto::cbor_field(args, "target").is_none() => None,
            ("assign" | "forward" | "deny", _) => {
                return Err("route rule requires a purpose");
            }
            (_, Some(_)) => return Err("only route assignment or denial takes a purpose"),
            (_, None) => None,
        };
        self.extensions
            .channel_routes
            .bind(self.session_runtime.current_session_generation);
        if self.ui_runtime.shutdown_requested
            || self.session_runtime.shutdown_published
            || self.main_agent_id() != Some(caller)
            || !self.main_agent_is_eligible(caller)
            || !self.agent_runtime.agent_registry.roster_valid
        {
            return Err("only the current canonical main can manage routes");
        }
        let owner = self.route_endpoint(caller).ok_or("caller is unavailable")?;
        let mut source = tau_proto::cbor_text_field(args, "source");
        let mut target = tau_proto::cbor_text_field(args, "target");
        let generation = tau_proto::cbor_text_field(args, "generation");
        let current = match tau_proto::cbor_field(args, "current") {
            Some(CborValue::Text(value)) if op == "forward" => Some(
                value
                    .parse::<u64>()
                    .map_err(|_| "invalid current message")?,
            ),
            Some(_) => return Err("only forward accepts a current message reference"),
            None => None,
        };
        if retry {
            if source.is_some()
                || target.is_some()
                || current.is_none()
                || tau_proto::cbor_field(args, "request").is_some()
            {
                return Err("retry with only forward, current and generation");
            }
            let route = self
                .forwardings()
                .find(|f| {
                    let a = &f.assignment;
                    !f.denied
                        && a.issuer == owner.member
                        && a.current == current
                        && Some(a.generation.to_string()) == generation
                })
                .ok_or("current message and generation must match an active assignment")?;
            let result = tau_proto::json_to_cbor(&route.row());
            self.publish_route_notes(
                vec![transition::Note {
                    route,
                    action: transition::Action::Forward,
                    live: false,
                }],
                (call.id.clone(), visible, call.tool_type),
                result,
            );
            return Ok(None);
        }
        let current_resource = if let Some(seq) = current {
            if self
                .forwardings()
                .any(|f| f.assignment.issuer == owner.member && f.assignment.current == current)
            {
                return Err(
                    "already assigned; use route list and retry only the copy with generation and current",
                );
            }
            self.prepare_current(&owner.member, seq, &mut source)?
        } else {
            None
        };
        let request = if let Some(value) = tau_proto::cbor_field(args, "request") {
            if source.is_some()
                || target.is_some()
                || generation.is_some()
                || !matches!(op.as_str(), "assign" | "reject")
            {
                return Err("use assign(request,purpose) or reject(request)");
            }
            let id = value
                .deserialized()
                .map_err(|_| "invalid route request id")?;
            let r = self.request_for_control(&owner.member, true, id)?;
            if !matches!(r.destination, RouteRequestDestination::Native { .. }) {
                return Err("peer routes use source and target, not a request");
            }
            if op == "reject" {
                if self.forwardings().any(|f| f.assignment.request == Some(id)) {
                    return Err("route was already granted; retry its assignment notice");
                }
                let body = format!(
                    "I rejected your route request {}. The message was not delivered. You can retry with a new request.",
                    r.id
                );
                self.publish_request_receipt(
                    &r,
                    true,
                    body,
                    caller,
                    (call.id.clone(), visible, call.tool_type),
                )
                .map_err(|_| "route decision receipt unavailable")?;
                return Ok(None);
            }
            if !self.request_admissible(&r) {
                return Err("original request is no longer assignable");
            }
            source = Some(r.destination.display_source());
            target = Some(r.worker.agent.to_string());
            Some(r)
        } else if op == "assign" {
            self.pending_request_for_assignment(&owner.member, source.as_deref(), target.as_deref())
        } else {
            None
        };
        if op == "notify" && source.is_none() && target.is_none() {
            let id = generation
                .as_deref()
                .ok_or("assignment generation required")?;
            let note = self
                .retry_note(id, &owner.member)
                .ok_or("original assignment unavailable")?;
            if note.action != transition::Action::Removed && note.route.assignment.purpose.is_none()
            {
                return Err("this assignment has no recorded purpose or pending notice");
            }
            let result = if note.action == transition::Action::Removed {
                CborValue::Text("removed".into())
            } else {
                tau_proto::json_to_cbor(&note.route.row())
            };
            self.publish_route_notes(
                vec![note],
                (call.id.clone(), visible, call.tool_type),
                result,
            );
            return Ok(None);
        }
        if op == "list" && source.is_none() && target.is_none() && generation.is_none() {
            return Ok(Some(self.list_channel_routes(Instant::now())));
        }
        if let Some(result) = self.peer_route_control(
            caller,
            call,
            &visible,
            purpose.as_ref(),
            current,
            source.as_deref(),
        ) {
            return result;
        }
        if request.is_none()
            && let Some(result) = self.try_handoff_control(
                &owner,
                call,
                &visible,
                &op,
                source.as_deref(),
                target.as_deref(),
                generation.as_deref(),
                purpose.as_ref(),
            )
        {
            return result.map(|()| None);
        }
        if self.extensions.channel_routes.pending.is_some() {
            return Err("another stable route mutation is pending");
        }
        let (op, source, generation) = if op == "delete" {
            let locator: RouteLocator = source.ok_or("delete requires a source")?.parse()?;
            if generation.is_none() && tau_proto::cbor_field(args, "generation").is_some() {
                return Err("invalid route generation");
            }
            let stable = self
                .stable_routes()
                .iter()
                .filter_map(|r| Some((&r.locator, r.assignment.as_ref()?)));
            let live = self
                .extensions
                .channel_routes
                .catalogs
                .values()
                .flat_map(|c| c.live.values().map(|(l, a)| (l, a)));
            let mut matches = stable.chain(live).filter(|(l, a)| {
                **l == locator
                    && generation
                        .as_ref()
                        .is_none_or(|g| *g == a.generation.to_string())
            });
            let id = matches
                .next()
                .ok_or("no matching route at this source")?
                .1
                .generation;
            if matches.next().is_some() {
                return Err("ambiguous source; include the generation from route list");
            }
            ("clear", None, Some(id.to_string()))
        } else {
            (op.as_str(), source, generation)
        };
        let (change, target, resource) = match (op, source, target, generation) {
            ("assign" | "forward" | "deny", Some(source), target, None)
                if native_deny || target.is_some() =>
            {
                let locator: RouteLocator = source.parse()?;
                let (connection, resource) = self
                    .extensions
                    .channel_routes
                    .catalogs
                    .iter()
                    .find_map(|(connection, cat)| {
                        cat.resources
                            .get(&locator)
                            .map(|r| (connection.clone(), r.clone()))
                    })
                    .ok_or("resource is not advertised")?;
                if let Some(r) = &request {
                    let RouteRequestDestination::Native {
                        resource: expected,
                        offer,
                    } = &r.destination
                    else {
                        return Err("expected native request");
                    };
                    if &resource != expected
                        || !self
                            .extensions
                            .channel_routes
                            .catalogs
                            .get(&connection)
                            .is_some_and(|c| c.outbound.contains_key(offer))
                    {
                        return Err("original offer replaced");
                    }
                }
                if let Some(exact) = &current_resource
                    && (!resource.scope.covers_in_same_bridge(&exact.scope)
                        || self.extensions.channel_routes.catalogs[&connection]
                            .resources
                            .get(&exact.locator)
                            != Some(exact))
                {
                    return Err("assigned resource does not cover current sender");
                }
                if resource.ordinary != *caller {
                    return Err("main is not the ordinary receiver");
                }
                let endpoint = if native_deny {
                    owner.clone()
                } else {
                    let target = AgentId::parse_reference(target.ok_or("missing target")?)
                        .map_err(|_| "invalid worker")?;
                    self.route_endpoint(&target)
                        .filter(|e| e.member != owner.member)
                        .ok_or("exact worker is unavailable")?
                };
                let assignment = RouteAssignment {
                    current,
                    request: request.as_ref().map(|r| r.id),
                    purpose,
                    issuer: owner.member.clone(),
                    target: endpoint.member.clone(),
                    generation: tau_proto::ObservationId::random(),
                };
                if matches!(resource.scope.lifetime(), RouteLifetime::Live { .. }) {
                    let cat = self
                        .extensions
                        .channel_routes
                        .catalogs
                        .get_mut(&connection)
                        .ok_or("connection unavailable")?;
                    let old = cat.live.insert(
                        resource.scope.clone(),
                        (locator.clone(), assignment.clone()),
                    );
                    self.notify_route_change(
                        old.map(|(l, a)| Forwarding::new(l, &a)),
                        Some(Forwarding::new(&locator, &assignment)),
                        true,
                        (call.id.clone(), visible, call.tool_type),
                    );
                    return Ok(None);
                }
                let change = SessionChannelRouteChanged {
                    session_id: self.session_runtime.current_session_id.clone(),
                    instance: self
                        .extensions
                        .entries
                        .get(&connection)
                        .ok_or("bridge unavailable")?
                        .name
                        .clone(),
                    scope: resource.scope.clone(),
                    locator,
                    assignment: Some(assignment),
                };
                (change, Some(endpoint), Some((connection, resource)))
            }
            ("clear", None, None, Some(generation)) => {
                for cat in self.extensions.channel_routes.catalogs.values_mut() {
                    if let Some(scope) = cat
                        .live
                        .iter()
                        .find(|(_, (_, a))| a.generation.to_string() == generation)
                        .map(|(s, _)| s.clone())
                    {
                        let (l, a) = cat.live.remove(&scope).expect("matched live scope");
                        self.notify_route_change(
                            Some(Forwarding::new(l, &a)),
                            None,
                            true,
                            (call.id.clone(), visible, call.tool_type),
                        );
                        return Ok(None);
                    }
                }
                let mut change = self
                    .stable_routes()
                    .iter()
                    .find(|r| {
                        r.assignment
                            .as_ref()
                            .is_some_and(|a| a.generation.to_string() == generation)
                    })
                    .cloned()
                    .ok_or("unknown route generation")?;
                change.assignment = None;
                (change, None, None)
            }
            _ => {
                return Err(
                    "use list, assign(source,target,purpose), clear(generation), or notify(generation)",
                );
            }
        };
        self.extensions.channel_routes.pending = Some(PendingMutation {
            old: self
                .stable_routes()
                .iter()
                .find(|r| r.instance == change.instance && r.scope == change.scope)
                .and_then(|r| Some(Forwarding::new(&r.locator, r.assignment.as_ref()?))),
            generation: self.session_runtime.current_session_generation,
            change: change.clone(),
            owner,
            target,
            resource,
            current_resource,
            call: (call.id.clone(), visible, call.tool_type),
        });
        self.publish_event(
            Some(super::super::harness_connection_id()),
            Event::SessionChannelRouteChanged(Box::new(change)),
        );
        Ok(None)
    }

    pub(in crate::harness) fn admit_channel_route_change(
        &mut self,
        change: &SessionChannelRouteChanged,
    ) -> bool {
        let request_live = change
            .assignment
            .as_ref()
            .and_then(|a| a.request.map(|id| (&a.issuer.agent, id)))
            .is_none_or(|(owner, id)| {
                self.asked_route(owner, id).is_some_and(|r| {
                    !self.request_decided(&r) && self.native_request_is_current(&r)
                })
            });
        let valid = request_live
            && self
                .extensions
                .channel_routes
                .pending
                .as_ref()
                .is_some_and(|p| {
                    &p.change == change
                        && p.generation == self.session_runtime.current_session_generation
                        && !self.ui_runtime.shutdown_requested
                        && !self.session_runtime.shutdown_published
                        && self.main_agent_id() == Some(&p.owner.member.agent)
                        && self.main_agent_is_eligible(&p.owner.member.agent)
                        && self.agent_runtime.agent_registry.roster_valid
                        && self.route_endpoint(&p.owner.member.agent).as_ref() == Some(&p.owner)
                        && self.tool_routing.tool_runtime.tool_agents.get(&p.call.0)
                            == Some(&p.owner.member.agent)
                        && p.target.as_ref().is_none_or(|t| {
                            self.route_endpoint(&t.member.agent).as_ref() == Some(t)
                        })
                        && p.resource.as_ref().is_none_or(|(source, r)| {
                            self.extensions
                                .channel_routes
                                .catalogs
                                .get(source)
                                .filter(|cat| {
                                    p.current_resource.as_ref().is_none_or(|exact| {
                                        cat.resources.get(&exact.locator) == Some(exact)
                                    })
                                })
                                .and_then(|cat| cat.resources.get(&r.locator))
                                == Some(r)
                        })
                });
        if !valid
            && self
                .extensions
                .channel_routes
                .pending
                .as_ref()
                .is_some_and(|p| &p.change == change)
        {
            self.finish_channel_route_change(change, false);
        }
        valid
    }

    pub(in crate::harness) fn finish_channel_route_change(
        &mut self,
        change: &SessionChannelRouteChanged,
        admitted: bool,
    ) {
        let Some(pending) = self.extensions.channel_routes.pending.take() else {
            return;
        };
        let actual = self
            .stable_routes()
            .iter()
            .find(|r| r.instance == change.instance && r.scope == change.scope)
            .and_then(|r| r.assignment.as_ref());
        let (call, visible, ty) = pending.call;
        if admitted && actual == change.assignment.as_ref() {
            self.notify_route_change(
                pending.old,
                actual.map(|a| Forwarding::new(&change.locator, a)),
                false,
                (call, visible, ty),
            );
        } else {
            self.finish_harness_owned_tool_with_error(
                &pending.owner.member.agent,
                call,
                visible,
                ty,
                "route policy was not committed".into(),
                None,
            );
        }
    }
}
