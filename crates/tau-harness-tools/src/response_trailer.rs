//! Callable internal tools that also authorize assistant response trailers.

use tau_harness::InternalToolHost;
use tau_proto::{BackgroundSupport, CborValue, ToolName, ToolSpec, ToolType};

use super::{REQUEST_ATTENTION_TOOL_NAME, STATUS_TOOL_NAME};

/// The two tools whose selectors also authorize response trailers.
pub(crate) fn handles(name: &ToolName) -> bool {
    matches!(
        name.as_str(),
        STATUS_TOOL_NAME | REQUEST_ATTENTION_TOOL_NAME
    )
}

/// Register one real tool, independently of model advertisement.
pub(crate) fn tool_spec(status: bool) -> ToolSpec {
    let (name, description, parameters) = if status {
        (
            STATUS_TOOL_NAME,
            "Report your working state.",
            serde_json::json!({
                "type": "object",
                "properties": {
                    "state": {"type": "string", "enum": ["working", "waiting", "blocked", "done"]},
                    "description": {"type": "string", "description": "Short, standalone description of your current state (up to 160 UTF-8 bytes)."}
                },
                "required": ["state", "description"],
                "additionalProperties": false
            }),
        )
    } else {
        (
            REQUEST_ATTENTION_TOOL_NAME,
            "Ask the user to act or decide.",
            serde_json::json!({
                "type": "object",
                "properties": {
                    "reason": {"type": "string", "description": "One short sentence saying what you need (up to 256 UTF-8 bytes)."}
                },
                "required": ["reason"],
                "additionalProperties": false
            }),
        )
    };
    ToolSpec {
        exec_signature: Some(if status {
            "(*, state: 'working' | 'waiting' | 'blocked' | 'done', description: str) -> str; report your working state with a short, standalone description (up to 160 UTF-8 bytes)".into()
        } else {
            "(*, reason: str) -> str; ask the user to act or decide in one short sentence (up to 256 UTF-8 bytes)".into()
        }),
        cancellable: false,
        provider_scope: None,
        name: ToolName::new(name),
        model_visible_name: None,
        description: Some(description.to_owned()),
        tool_type: ToolType::Function,
        parameters: Some(parameters),
        format: None,
        tags: Vec::new(),
        enabled_by_default: status,
        background_support: Some(BackgroundSupport::Never),
        examples: Vec::new(),
    }
}

/// Validate arguments and apply the same control as the corresponding trailer.
pub(crate) fn handle_started(host: &mut InternalToolHost<'_>, started: &tau_proto::ToolStarted) {
    let Some(owner) = host.agent_owned_internal_started_call(started) else {
        if let Some((cid, call, visible_name)) = host.internal_started_call(started) {
            host.finish_tool_with_error(
                &cid,
                call.id,
                visible_name,
                call.tool_type,
                "only the owning agent may invoke this tool".to_owned(),
                None,
            );
        }
        return;
    };
    let call = owner.call();
    let value = |name: &str| {
        tau_proto::cbor_text_field(&call.arguments, name)
            .ok_or_else(|| format!("{name} must be a string"))
    };
    let result = if call.name.as_str() == STATUS_TOOL_NAME {
        value("state")
            .and_then(|state| host.apply_status_tool(&owner, &state, value("description")?))
    } else {
        value("reason").and_then(|reason| host.apply_attention_tool(&owner, &reason))
    };
    match result {
        Ok(display) => host.finish_tool_with_cbor_result(
            owner.conversation_id(),
            call.id.clone(),
            owner.visible_tool_name().clone(),
            call.tool_type,
            CborValue::Text(
                if call.name.as_str() == STATUS_TOOL_NAME {
                    "Status reported."
                } else {
                    "Attention requested."
                }
                .to_owned(),
            ),
            Some(display),
        ),
        Err(error) => host.finish_tool_with_error(
            owner.conversation_id(),
            call.id.clone(),
            owner.visible_tool_name().clone(),
            call.tool_type,
            error,
            None,
        ),
    }
}
