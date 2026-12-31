//! Native dispatch inputs are closed by the selected action, not by a union
//! of vendor fields in the model tool description.
use std::collections::HashSet;

use serde::Deserialize;

use super::*;

pub(super) fn valid_actions(actions: &[RouteAction]) -> bool {
    let mut names = HashSet::new();
    (1..=32).contains(&actions.len())
        && actions.iter().all(|a| {
            !a.name.is_empty()
                && a.name != "describe"
                && a.name.len() <= 64
                && a.name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                && names.insert(&a.name)
                && a.options.get("type").and_then(|v| v.as_str()) == Some("object")
                && a.options
                    .get("additionalProperties")
                    .and_then(|v| v.as_bool())
                    == Some(false)
                && a.options.to_string().len() <= 8192
                && a.modes.len() <= 2
                && (a.name == "message" || (a.modes.is_empty() && !a.attachments_only))
        })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NativeMessage {
    recipient_id: String,
    message: Option<String>,
    #[serde(default)]
    attachments: Vec<RouteAttachment>,
    attachment_mode: Option<AttachmentMode>,
    options: Option<serde_json::Value>,
}

impl NativeMessage {
    /// Check native limits without replacing omitted direct options.
    pub(super) fn validate_direct(&self, action: &RouteAction) -> Result<(), String> {
        validate_options_object(self.options.as_ref())?;
        validate_message_and_attachments(
            action,
            self.message.as_deref(),
            &self.attachments,
            self.attachment_mode,
        )
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeAction {
    destination: String,
    operation: String,
    options: Option<serde_json::Value>,
}

pub(super) fn parse(call: &AgentToolCall) -> Result<(String, OutboundArguments), String> {
    if call.name.as_str() == "message" {
        let a = parse_message(&call.arguments)?;
        return native_args(
            a.recipient_id,
            "message".into(),
            a.message,
            a.attachments,
            a.attachment_mode,
            a.options,
        );
    }
    let a: NativeAction = call
        .arguments
        .deserialized()
        .map_err(|e| format!("invalid native action: {e}"))?;
    if a.operation == "message" {
        return Err("use message for sends".into());
    }
    native_args(
        a.destination,
        a.operation,
        None,
        Vec::new(),
        None,
        a.options,
    )
}

pub(super) fn parse_message(arguments: &CborValue) -> Result<NativeMessage, String> {
    arguments
        .deserialized()
        .map_err(|e| format!("invalid native message: {e}"))
}

fn native_args(
    address: String,
    operation: String,
    message: Option<String>,
    attachments: Vec<RouteAttachment>,
    attachment_mode: Option<AttachmentMode>,
    options: Option<serde_json::Value>,
) -> Result<(String, OutboundArguments), String> {
    validate_options_object(options.as_ref())?;
    let options = options.unwrap_or_else(|| serde_json::json!({}));
    Ok((
        address,
        OutboundArguments {
            operation,
            message,
            attachments,
            attachment_mode,
            options,
        },
    ))
}

fn validate_options_object(options: Option<&serde_json::Value>) -> Result<(), String> {
    if options.is_some_and(|value| !value.is_object() || value.to_string().len() > 8192) {
        return Err("expected a bounded options object".into());
    }
    Ok(())
}

pub(super) fn validate(action: &RouteAction, args: &OutboundArguments) -> Result<(), String> {
    validate_message_and_attachments(
        action,
        args.message.as_deref(),
        &args.attachments,
        args.attachment_mode,
    )?;
    tau_proto::validate_argument_schema(&action.options, &tau_proto::json_to_cbor(&args.options))
        .map_err(|e| format!("invalid native options: {e}"))
}

fn validate_message_and_attachments(
    action: &RouteAction,
    message: Option<&str>,
    attachments: &[RouteAttachment],
    attachment_mode: Option<AttachmentMode>,
) -> Result<(), String> {
    if attachments.len() > 10
        || attachments.is_empty() != attachment_mode.is_none()
        || attachment_mode.is_some_and(|mode| !action.modes.contains(&mode))
    {
        return Err("unsupported attachment count or mode".into());
    }
    if action.name == "message"
        && message.is_none_or(|m| m.trim().is_empty())
        && (attachments.is_empty() || !action.attachments_only)
    {
        return Err("destination requires text".into());
    }
    for file in attachments {
        if file.filename.as_deref().is_some_and(|s| {
            s.is_empty()
                || s.len() > 255
                || matches!(s, "." | "..")
                || s.contains(['/', '\\'])
                || s.chars().any(char::is_control)
        }) || file
            .content_type
            .as_deref()
            .is_some_and(|s| s.is_empty() || s.len() > 255 || s.chars().any(char::is_control))
        {
            return Err("invalid attachment metadata".into());
        }
    }
    Ok(())
}
