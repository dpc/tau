//! Harness-owned tool for ending the current session.

use std::sync::Arc;

use tau_proto::{BackgroundSupport, CborValue, Event, ToolName, ToolSpec, ToolType};

use crate::{HarnessError, InternalToolHandler, InternalToolHost};

/// Model-visible name of the harness-owned session shutdown tool.
pub(crate) const SHUTDOWN_TOOL_NAME: &str = "shutdown";

/// Stateless handler for the opt-in session shutdown tool.
struct ShutdownTool;

impl InternalToolHandler for ShutdownTool {
    fn tool_specs(&self) -> Vec<ToolSpec> {
        vec![ToolSpec {
            exec_signature: None,
            name: ToolName::new(SHUTDOWN_TOOL_NAME),
            model_visible_name: None,
            description: Some(
                "Gracefully shut down the current Tau session, including all its agents and attached UIs. \
                 Use sparingly, only when the whole session should end."
                    .to_owned(),
            ),
            tool_type: ToolType::Function,
            parameters: Some(serde_json::json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            })),
            format: None,
            tags: Vec::new(),
            enabled_by_default: false,
            background_support: Some(BackgroundSupport::Never),
            cancellable: false,
            provider_scope: None,
            examples: Vec::new(),
        }]
    }

    fn handles(&self, internal_tool_name: &ToolName) -> bool {
        internal_tool_name.as_str() == SHUTDOWN_TOOL_NAME
    }

    fn handle_event(
        &self,
        host: &mut InternalToolHost<'_>,
        event: &Event,
    ) -> Result<(), HarnessError> {
        let Event::ToolStarted(started) = event else {
            return Ok(());
        };
        let Some((cid, call, visible_name)) = host.internal_started_call(started) else {
            return Ok(());
        };
        let decision = if let Some(owner) = host.agent_owned_internal_started_call(started) {
            if call.arguments == CborValue::Map(Vec::new()) {
                host.prepare_agent_shutdown(&owner)
            } else {
                Err("`shutdown` takes no arguments.")
            }
        } else {
            Err("Only an agent can invoke `shutdown`.")
        };
        match decision {
            Ok(()) => host.finish_tool_with_cbor_result(
                &cid,
                call.id,
                visible_name,
                call.tool_type,
                CborValue::Text("Session shutdown requested.".to_owned()),
                None,
            ),
            Err(error) => host.finish_tool_with_error(
                &cid,
                call.id,
                visible_name,
                call.tool_type,
                error.to_owned(),
                None,
            ),
        }
        Ok(())
    }
}

/// Return the intrinsic handler installed by every harness.
pub(crate) fn handler() -> Arc<dyn InternalToolHandler> {
    Arc::new(ShutdownTool)
}
