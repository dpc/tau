//! Compact tool rows, separate from the routable addresses and result payloads.

use tau_proto::{
    CborValue, PROGRESS_INDICATOR_TEXT, ToolProgress, ToolUseState, ToolUseStatus, cbor_field,
    cbor_text_field,
};

use super::*;

/// Route or peer-consent operation and its identifying inputs, retained until
/// settlement for both traditional and codemode calls.
///
/// See the [tool row guidance](../../../../tau-cli/AGENTS.md): emit complete
/// display states here instead of interpreting these tools in the renderer.
#[derive(Clone)]
pub(in crate::harness) struct ControlDisplay {
    /// Display fields shared by success and error.
    state: ToolUseState,
    /// Requested occurrence until the copy is confirmed.
    current: Option<u64>,
}

impl ControlDisplay {
    /// Describe only the fields that identify the requested operation.
    pub(in crate::harness) fn route(args: &CborValue) -> Self {
        let mode = match cbor_field(args, "operation") {
            None => "list",
            Some(CborValue::Text(op)) => match op.as_str() {
                "forward" if cbor_field(args, "generation").is_some() => "forward retry",
                "list" | "assign" | "forward" | "deny" | "delete" | "clear" | "notify" => op,
                _ => "",
            },
            _ => "",
        };
        let source = match cbor_field(args, "source") {
            Some(CborValue::Text(source)) if super::cli::is_cli_source(source) => {
                Some("CLI reply".into())
            }
            Some(CborValue::Text(source)) if source.starts_with('&') => {
                parse_peer_source(source).ok().map(|_| source.clone())
            }
            Some(CborValue::Text(source)) => RouteLocator::parse_tool_address(source)
                .ok()
                .map(|locator| locator.message_address()),
            _ => None,
        };
        let target = cbor_text_field(args, "target").and_then(|s| AgentId::parse_reference(s).ok());
        let mut display = Self {
            state: ToolUseState {
                mode: mode.into(),
                ..Default::default()
            },
            current: mode
                .starts_with("forward")
                .then(|| cbor_text_field(args, "current")?.parse().ok())
                .flatten(),
        };
        display.endpoints(source.as_deref(), target.as_ref());
        if matches!(mode, "clear" | "notify" | "delete")
            && let Some(chip) = generation_chip(args)
        {
            display.state.info_chips.push(chip);
        }
        display
    }

    /// Describe the consent operation, peer and optional revoke generation.
    pub(in crate::harness) fn session_connect(args: &CborValue) -> Self {
        let mode = cbor_text_field(args, "operation")
            .filter(|mode| {
                matches!(
                    mode.as_str(),
                    "list" | "inspect" | "offer" | "accept" | "revoke"
                )
            })
            .unwrap_or_default();
        let peer = cbor_text_field(args, "peer").and_then(|peer| {
            peer.strip_prefix('&')
                .unwrap_or(&peer)
                .parse::<tau_proto::SessionId>()
                .ok()
        });
        let info_chips = if mode == "revoke" {
            generation_chip(args).into_iter().collect()
        } else {
            Vec::new()
        };
        Self {
            state: ToolUseState {
                mode,
                args: peer.map(|peer| format!("&{peer}")).unwrap_or_default(),
                info_chips,
                ..Default::default()
            },
            current: None,
        }
    }

    /// Publish the same identifying fields while the operation is in flight.
    pub(in crate::harness) fn publish_progress(
        &self,
        harness: &mut Harness,
        actor: &AgentId,
        call: &AgentToolCall,
        visible: &ToolName,
    ) {
        let mut display = self.state.clone();
        if let Some(seq) = self.current {
            display.info_chips.push(format!("current #{seq}"));
        }
        harness.publish_channel_tool_progress(actor, call, visible, display);
    }

    /// Replace request aliases with the committed or retried route endpoints.
    pub(in crate::harness) fn with_route(mut self, route: &Forwarding) -> Self {
        let target = (!route.assignment.denies_inbound()).then_some(&route.assignment.target.agent);
        self.endpoints(Some(&route.source), target);
        self
    }

    fn endpoints(&mut self, source: Option<&str>, target: Option<&AgentId>) {
        self.state.info_chips.retain(|chip| !chip.starts_with('@'));
        let source = source.unwrap_or_default();
        self.state.args = match (self.state.mode.as_str(), target) {
            ("deny", None) if !source.is_empty() => format!("inbound {source}"),
            ("deny", Some(worker)) if !source.is_empty() => format!("@{worker} → {source}"),
            ("deny" | "forward" | "forward retry" | "assign" | "notify", Some(worker)) => {
                self.state.info_chips.insert(0, format!("@{worker}"));
                source.to_owned()
            }
            _ => source.to_owned(),
        };
    }

    /// Summarize the inventory already assembled for the model.
    pub(super) fn listed(mut self, result: &CborValue) -> ToolUseState {
        for (key, noun) in [("assignments", "rule"), ("resources", "resource")] {
            if let Some(CborValue::Array(items)) = cbor_field(result, key) {
                let count = items.len();
                let plural = if count == 1 { "" } else { "s" };
                self.state
                    .info_chips
                    .push(format!("{count} {noun}{plural}"));
            }
        }
        self.finished(None, None)
    }

    /// Render a confirmed copy separately from the requested reference.
    pub(in crate::harness) fn finished(
        mut self,
        copied: Option<u64>,
        error: Option<&str>,
    ) -> ToolUseState {
        if let Some(seq) = copied {
            self.state.info_chips.push(format!("copied #{seq}"));
        } else if let Some(seq) = self.current {
            self.state.info_chips.push(format!("current #{seq}"));
        }
        if let Some(error) = error {
            self.state.status = ToolUseStatus::Error;
            self.state.status_text = error.lines().next().unwrap_or_default().to_owned();
        } else {
            self.state.status_text = "ok".into();
        }
        self.state
    }
}

fn generation_chip(args: &CborValue) -> Option<String> {
    let id = cbor_text_field(args, "generation")?;
    (id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| format!("gen {}…", &id[..8]))
}

/// Show the native operation and destination without projecting its options.
pub(super) fn channel_action_display(args: &CborValue) -> ToolUseState {
    let mode = cbor_text_field(args, "operation")
        .filter(|op| {
            !op.is_empty()
                && op.len() <= 64
                && op.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
        .unwrap_or_default();
    let args = cbor_text_field(args, "destination")
        .and_then(|address| RouteLocator::parse_tool_address(&address).ok())
        .map(|locator| locator.message_address())
        .unwrap_or_default();
    ToolUseState {
        mode,
        args,
        status_text: "ok".into(),
        ..Default::default()
    }
}

impl Harness {
    /// Retain recognized inputs on a schema rejection of a built-in channel
    /// call. The canonical diagnostic supplies the error label.
    pub(in crate::harness) fn channel_validation_error_display(
        tool: &ToolName,
        args: &CborValue,
    ) -> Option<ToolUseState> {
        let mut display = match tool.as_str() {
            "channel_action" => channel_action_display(args),
            "route" => ControlDisplay::route(args).finished(None, None),
            "session_connect" => ControlDisplay::session_connect(args).state,
            _ => return None,
        };
        display.status = ToolUseStatus::Error;
        display.status_text.clear();
        Some(display)
    }

    /// Publish the channel-operation row in the owning UI, including nested
    /// correlation when the call originated inside codemode.
    pub(super) fn publish_channel_tool_progress(
        &mut self,
        actor: &AgentId,
        call: &AgentToolCall,
        visible: &ToolName,
        mut display: ToolUseState,
    ) {
        display.status = ToolUseStatus::InProgress;
        display.status_text = PROGRESS_INDICATOR_TEXT.to_owned();
        display.parent_call_id = self
            .tool_routing
            .tool_runtime
            .exec_inner_calls
            .get(&call.id)
            .map(|owner| owner.parent_call_id.clone());
        self.publish_for_agent(
            actor,
            Event::ToolProgress(ToolProgress {
                call_id: call.id.clone(),
                tool_name: visible.clone(),
                message: None,
                progress: None,
                display: Some(display),
            }),
        );
    }
}
