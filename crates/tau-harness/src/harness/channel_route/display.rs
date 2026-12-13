//! Compact tool rows, separate from the routable addresses and result payloads.

use tau_proto::{CborValue, ToolUseState, ToolUseStatus, cbor_field, cbor_text_field};

use super::*;

/// Requested operation and planned occurrence, retained until settlement.
#[derive(Clone)]
pub(in crate::harness) struct RouteDisplay {
    /// Display fields shared by success and error.
    state: ToolUseState,
    /// Requested occurrence until the copy is confirmed.
    current: Option<u64>,
}

impl RouteDisplay {
    /// Describe only the fields that identify the requested operation.
    pub(in crate::harness) fn requested(args: &CborValue) -> Self {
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
        if let Some(id) = cbor_text_field(args, "generation")
            && id.len() == 32
            && id.bytes().all(|b| b.is_ascii_hexdigit())
            && matches!(mode, "clear" | "notify" | "delete")
        {
            display.state.info_chips.push(format!("gen {}…", &id[..8]));
        }
        display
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
