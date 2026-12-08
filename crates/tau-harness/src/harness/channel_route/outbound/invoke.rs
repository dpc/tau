use super::*;

impl Harness {
    /// Classify without looking at the catalog: a reconnect or retirement
    /// must never reinterpret a native send as a peer send, or vice versa.
    pub(crate) fn native_message_address(address: &str) -> bool {
        if address.starts_with("!bridge:") || address.starts_with("!route:") {
            return true;
        }
        if let Some((session, agent)) = address.split_once('/')
            && tau_proto::SessionId::parse(session).is_ok()
            && AgentId::parse_reference(agent).is_ok()
        {
            return false;
        }
        address.parse::<RouteLocator>().is_ok()
    }

    pub(crate) fn run_outbound_call(
        &mut self,
        actor: &AgentId,
        call: &AgentToolCall,
        visible: ToolName,
    ) {
        let result = self.dispatch_outbound_call(actor, call, &visible);
        match result {
            Ok(None) => {}
            Ok(Some(value)) => self.finish_harness_owned_tool_with_cbor_result(
                actor,
                call.id.clone(),
                visible,
                call.tool_type,
                value,
                None,
            ),
            Err(error) => self.finish_harness_owned_tool_with_error(
                actor,
                call.id.clone(),
                visible,
                call.tool_type,
                error,
                None,
            ),
        }
    }

    fn outbound_addresses(
        &self,
        address: &str,
        operation: &str,
    ) -> Vec<(ConnectionId, ObservationId, Offer)> {
        let lookup = address.strip_prefix("!bridge:");
        self.extensions
            .channel_routes
            .catalogs
            .iter()
            .flat_map(|(source, cat)| {
                cat.outbound.iter().filter_map(move |(handle, offer)| {
                    let resource = &offer.destination.resource;
                    let matched = lookup.map_or_else(
                        || {
                            (operation == "describe"
                                || (operation == "message" && offer.destination.requestable))
                                && offer.destination.reply.is_none()
                                && resource.locator.as_str()
                                    == address.strip_prefix("!route:").unwrap_or(address)
                        },
                        |text| {
                            text.split_once('/').is_some_and(|(instance, id)| {
                                instance == resource.locator.instance() && id == handle.to_string()
                            })
                        },
                    );
                    matched.then(|| (source.clone(), *handle, offer.clone()))
                })
            })
            .collect()
    }

    fn dispatch_outbound_call(
        &mut self,
        actor: &AgentId,
        call: &AgentToolCall,
        visible: &ToolName,
    ) -> Result<Option<CborValue>, String> {
        let (address, args) = arguments::parse(call)?;
        let describe = args.operation == "describe";
        let candidates = self.outbound_addresses(&address, &args.operation);
        if describe {
            if args.options != serde_json::json!({}) {
                return Err("describe takes no options".into());
            }
            let mut rows = Vec::new();
            for (source, handle, offer) in candidates {
                let actions = offer
                    .destination
                    .actions
                    .iter()
                    .filter(|action| {
                        self.outbound_grant(&source, actor, &offer, action)
                            .is_some()
                    })
                    .collect::<Vec<_>>();
                if !actions.is_empty() {
                    rows.push(serde_json::json!({"destination": format!("!bridge:{}/{handle}", offer.destination.resource.locator.instance()),"actions": actions}));
                }
            }
            if rows.is_empty() {
                return Err("no authorized outbound destination".into());
            }
            return Ok(Some(tau_proto::json_to_cbor(&serde_json::json!(rows))));
        }
        let [(source, handle, offer)] = candidates.as_slice() else {
            return Err("unknown or retired outbound address".into());
        };
        let action = offer
            .destination
            .actions
            .iter()
            .find(|a| a.name == args.operation)
            .ok_or("unsupported native operation")?;
        let grant = self.outbound_grant(source, actor, offer, action);
        if grant.is_none() {
            let (owner, worker) = self
                .native_request_parties(source, actor, offer, action)
                .ok_or("no current native authority")?;
            arguments::validate(action, &args)?;
            let request = RouteRequest {
                id: ObservationId::random(),
                owner,
                worker,
                destination: RouteRequestDestination::Native {
                    resource: offer.destination.resource.clone(),
                    offer: *handle,
                },
            };
            let mut body = args.message.unwrap_or_default();
            for a in args.attachments {
                body.push('\n');
                body.push_str(&tau_proto::blob_reference(a.blob.key()));
            }
            if args.options != serde_json::json!({}) {
                body.push_str(&format!("\nOptions: {}", args.options));
            }
            self.begin_route_request(
                request,
                body,
                (call.id.clone(), visible.clone(), call.tool_type),
            )?;
            return Ok(None);
        }
        let grant = grant.expect("checked above");
        arguments::validate(action, &args)?;
        if self
            .extensions
            .channel_routes
            .attempts
            .values()
            .any(|a| a.call == call.id)
        {
            return Err("outbound call already dispatched".into());
        }
        let attempt = ObservationId::random();
        let pending = Attempt {
            instance: self
                .extensions
                .entries
                .get(source)
                .ok_or("native bridge unavailable")?
                .instance_id,
            confirmation: if action.name == "message"
                && args.attachments.is_empty()
                && args.message.as_ref().is_some_and(|s| !s.is_empty())
            {
                Confirmation::BeforeAdmission
            } else {
                Confirmation::Unsupported
            },
            source: source.clone(),
            call: call.id.clone(),
            handle: *handle,
            operation: action.name.clone(),
            grant: grant.clone(),
            visible: visible.clone(),
        };
        let invoke = OutboundInvoke {
            session_id: self.session_runtime.current_session_id.clone(),
            call_id: call.id.clone(),
            attempt,
            destination: offer.destination.key,
            actor: grant.actor,
            authority: grant.authority,
            assignment: grant.assignment,
            arguments: args,
        };
        let queued = self
            .runtime_io
            .bus
            .send_to(
                source,
                None,
                HarnessOutputMessage::OutboundInvoke(Box::new(invoke)),
            )
            .is_ok_and(|r| r.delivered_to.contains(source));
        if !queued {
            return Err("bridge dispatch unavailable".into());
        }
        self.extensions
            .channel_routes
            .attempts
            .insert(attempt, pending);
        Ok(None)
    }
}
