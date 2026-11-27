//! Shared compact metadata for synchronous and asynchronous message completion.

use tau_proto::{
    CborValue, PeerMessageReviewReference, ToolName, ToolUseState, ToolUseStats, ToolUseStatus,
};

pub(crate) const MESSAGE_TOOL_NAME: &str = "message";

/// Retain the built-in message recipient on schema rejection. Leave the error
/// label unset so the UI uses the canonical validation diagnostic.
pub(crate) fn message_validation_error_display(
    tool_name: &ToolName,
    is_internal: bool,
    arguments: &CborValue,
) -> Option<ToolUseState> {
    if !is_internal || tool_name.as_str() != MESSAGE_TOOL_NAME {
        return None;
    }
    let args = message_recipient_display(arguments)?;
    Some(ToolUseState {
        args,
        status: ToolUseStatus::Error,
        ..Default::default()
    })
}

fn message_recipient_display(arguments: &CborValue) -> Option<String> {
    tau_proto::cbor_text_field(arguments, "recipient_id")
        .filter(|recipient| !recipient.trim().is_empty())
}

/// Describe the original recipient and text-body size without retaining the
/// body.
///
/// Missing or non-text arguments omit their corresponding metadata. Callers
/// supply progress/error status separately; the default describes success.
pub fn message_tool_display(arguments: &CborValue) -> ToolUseState {
    ToolUseState {
        args: message_recipient_display(arguments).unwrap_or_default(),
        stats: tau_proto::cbor_text_field(arguments, "message")
            .map(|text| ToolUseStats::for_text(&text))
            .unwrap_or_default(),
        status_text: "ok".to_owned(),
        ..Default::default()
    }
}

/// Identify an immutable review occurrence without exposing the review body.
pub fn peer_review_release_display(reference: &PeerMessageReviewReference) -> ToolUseState {
    ToolUseState {
        args: format!(
            "@{} #{}",
            reference.main_agent_id, reference.durable_event_seq
        ),
        status_text: "ok".to_owned(),
        ..Default::default()
    }
}
