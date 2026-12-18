use super::*;

// An unauthorized private offer and an absent offer have the same model-visible
// denial.
const UNAVAILABLE: &str = "no authorized outbound destination";

impl Harness {
    /// Classify without looking at the catalog: a reconnect or retirement
    /// must never reinterpret a native send as a peer send, or vice versa.
    pub(crate) fn native_message_address(address: &str) -> bool {
        // CLI reply addresses are slashless, but a bridge can start with
        // `cli-`.
        if address.starts_with("!route:") || (address.starts_with('!') && address.contains('/')) {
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
        let display = (call.name.as_str() == crate::message_tool_display::MESSAGE_TOOL_NAME)
            .then(|| crate::message_tool_display(&call.arguments));
        if let Some(mut progress) = display.clone() {
            progress.status = ToolUseStatus::InProgress;
            progress.status_text = tau_proto::PROGRESS_INDICATOR_TEXT.to_owned();
            progress.parent_call_id = self
                .tool_routing
                .tool_runtime
                .exec_inner_calls
                .get(&call.id)
                .map(|owner| owner.parent_call_id.clone());
            self.publish_for_agent(
                actor,
                Event::ToolProgress(tau_proto::ToolProgress {
                    call_id: call.id.clone(),
                    tool_name: visible.clone(),
                    message: None,
                    progress: None,
                    display: Some(progress),
                }),
            );
        }
        let result = self.dispatch_outbound_call(actor, call, &visible, display.clone());
        match result {
            Ok(None) => {}
            Ok(Some(value)) => self.finish_harness_owned_tool_with_cbor_result(
                actor,
                call.id.clone(),
                visible,
                call.tool_type,
                value,
                display,
            ),
            Err(error) => self.finish_harness_owned_tool_with_display_error(
                actor,
                call.id.clone(),
                visible,
                call.tool_type,
                error,
                None,
                outbound_error_display(display),
            ),
        }
    }

    fn outbound_address(&self, address: &str) -> Option<(ConnectionId, ObservationId, Offer)> {
        let locator = RouteLocator::parse_tool_address(address).ok()?;
        self.extensions
            .channel_routes
            .catalogs
            .iter()
            .find_map(|(source, catalog)| {
                catalog
                    .outbound
                    .iter()
                    .find(|(_, offer)| offer.destination.resource.locator == locator)
                    .map(|(handle, offer)| (source.clone(), *handle, offer.clone()))
            })
    }

    fn describe_action(action: &RouteAction, hidden: bool) -> serde_json::Value {
        let mut description = serde_json::json!(action);
        if hidden {
            description
                .as_object_mut()
                .expect("route action object")
                .remove("backing");
        }
        description
    }

    fn dispatch_outbound_call(
        &mut self,
        actor: &AgentId,
        call: &AgentToolCall,
        visible: &ToolName,
        display: Option<ToolUseState>,
    ) -> Result<Option<CborValue>, String> {
        let (address, args) = arguments::parse(call)?;
        let describe = args.operation == "describe";
        if describe && args.options != serde_json::json!({}) {
            return Err("describe takes no options".into());
        }
        let scoped = self.outbound_address(&address);
        if describe {
            let locator = RouteLocator::parse_tool_address(&address).map_err(|_| UNAVAILABLE)?;
            let runtime = &self.tool_routing.tool_runtime;
            let prompt = runtime
                .exec_inner_calls
                .get(&call.id)
                .map(|e| &e.prompt)
                .or_else(|| {
                    self.prompt_coordination
                        .prompt_runtime
                        .tool_call_prompt(&call.id)
                });
            let direct = self.direct_message_for(actor, prompt, &locator)?;
            let mut actions = Vec::new();
            if let Some(d) = &direct {
                actions.push(Self::describe_action(&d.action(), true));
            }
            if let Some((source, _, offer)) = &scoped {
                for action in &offer.destination.actions {
                    if direct.is_some() && action.name == "message" {
                        continue;
                    }
                    if self.outbound_grant(source, actor, offer, action).is_some() {
                        let hidden = self
                            .tool_routing
                            .registry
                            .resolve_provider(action.backing.as_str())
                            .is_some_and(|provider| provider.tool.is_route_backing_only());
                        actions.push(Self::describe_action(action, hidden));
                    }
                }
            }
            if actions.is_empty() {
                return Err(UNAVAILABLE.into());
            }
            return Ok(Some(tau_proto::json_to_cbor(
                &serde_json::json!([{ "destination": locator.message_address(), "actions": actions }]),
            )));
        }
        let (ref source, handle, ref offer) = scoped.ok_or(UNAVAILABLE)?;
        let action = offer
            .destination
            .actions
            .iter()
            .find(|a| a.name == args.operation)
            .ok_or(UNAVAILABLE)?;
        let grant = self.outbound_grant(source, actor, offer, action);
        if grant.is_none() {
            let (owner, worker) = self
                .native_draft_parties(source, actor, offer, action)
                .ok_or(UNAVAILABLE)?;
            arguments::validate(action, &args)?;
            let mut body = args.message.unwrap_or_default();
            for a in args.attachments {
                body.push('\n');
                body.push_str(&tau_proto::blob_reference(a.blob.key()));
            }
            if args.options != serde_json::json!({}) {
                body.push_str(&format!("\nOptions: {}", args.options));
            }
            self.report_native_draft(
                (owner, worker),
                (source.clone(), handle),
                &offer.destination.resource.locator,
                body,
                (call.id.clone(), visible.clone(), call.tool_type),
                display,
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
            handle,
            operation: action.name.clone(),
            grant: grant.clone(),
            visible: visible.clone(),
            display,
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
