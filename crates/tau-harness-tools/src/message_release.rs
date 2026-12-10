//! Narrow approval of immutable retained peer reviews by session main.

use tau_harness::{AgentId, AgentToolCall, HarnessError, InternalToolHost};
use tau_proto::{
    BackgroundSupport, CborValue, PeerMessageReviewReference, ToolName, ToolSpec, ToolType,
};

/// Model-visible operation accepts a retained occurrence reference, never
/// replacement message facts.
pub(super) fn tool_spec(reject: bool) -> ToolSpec {
    let mut parameters = serde_json::json!({
        "type": "object",
        "properties": {
            "reference": {
                "type": "object",
                "properties": {
                    "main_agent_id": {"type": "string", "description": "Canonical main owning the review journal."},
                    "durable_event_seq": {"type": "integer", "minimum": 0, "description": "Accepted review occurrence sequence."}
                },
                "required": ["main_agent_id", "durable_event_seq"],
                "additionalProperties": false
            },
            "notice": {"type": "string", "description": "Separate local-agent guidance, at most 64 KiB. Never edits the original peer message."}
        },
        "required": ["reference"],
        "additionalProperties": false
    });
    if reject {
        parameters["required"] = serde_json::json!(["reference", "notice"]);
        parameters["properties"]["notice"]["minLength"] = serde_json::json!(1);
    } else {
        parameters["properties"]["allow"] = serde_json::json!({
            "type": "string", "enum": ["message", "direction", "conversation"], "default": "message",
            "description": "Only this message (default), its exact agent-pair direction, or both directions. Communication permission only; the remote session's gate remains independent."
        });
    }
    ToolSpec {
        exec_signature: None,
        cancellable: false,
        provider_scope: None,
        name: ToolName::new(if reject { super::MESSAGE_REJECT_TOOL_NAME } else { super::MESSAGE_RELEASE_TOOL_NAME }),
        model_visible_name: None,
        description: Some(if reject {
            "Reject one retained peer review and deliver a separate explanation to our local agent."
        } else {
            "Approve immutable delivery of a retained inbound or outbound review, optionally allowing this exact pair's direction or conversation and notifying our local agent."
        }.to_owned()),
        tool_type: ToolType::Function,
        parameters: Some(parameters),
        format: None,
        tags: Vec::new(),
        enabled_by_default: true,
        background_support: Some(BackgroundSupport::Never),
        examples: Vec::new(),
    }
}

/// Parses only the occurrence identity; core schema validation rejects unknown
/// fields before this production handler runs.
fn parse_reference(arguments: &CborValue) -> Result<PeerMessageReviewReference, String> {
    let reference = tau_proto::cbor_field(arguments, "reference")
        .ok_or_else(|| "reference is required".to_owned())?;
    let main = tau_proto::cbor_text_field(reference, "main_agent_id")
        .ok_or_else(|| "reference.main_agent_id must be a string".to_owned())?;
    let seq = tau_proto::cbor_int_field(reference, "durable_event_seq")
        .and_then(|seq| u64::try_from(seq).ok())
        .ok_or_else(|| "reference.durable_event_seq must be a nonnegative u64".to_owned())?;
    Ok(PeerMessageReviewReference {
        main_agent_id: AgentId::parse(main).map_err(|error| error.to_string())?,
        durable_event_seq: seq,
    })
}

/// Tracks the original tool before calling the host, allowing both immediate
/// commit completion and deferred/intercepted publication.
pub(super) fn handle_tool_call(
    host: &mut InternalToolHost<'_>,
    conversation_id: &AgentId,
    call: &AgentToolCall,
    visible_tool_name: ToolName,
    reject: bool,
) -> Result<(), HarnessError> {
    host.ensure_internal_tool_tracking(conversation_id, call, &visible_tool_name);
    let mut display = parse_reference(&call.arguments)
        .ok()
        .map(|reference| tau_harness::peer_review_release_display(&reference))
        .unwrap_or_default();
    let result = parse_reference(&call.arguments).and_then(|source| {
        let notice = tau_proto::cbor_text_field(&call.arguments, "notice");
        let action = if reject {
            tau_proto::PeerMessageReviewAction::Reject {
                notice: notice.ok_or_else(|| "rejection requires notice".to_owned())?,
            }
        } else {
            let allow = match tau_proto::cbor_text_field(&call.arguments, "allow")
                .as_deref()
                .unwrap_or("message")
            {
                "message" => tau_proto::PeerMessageReviewAllow::Message,
                "direction" => tau_proto::PeerMessageReviewAllow::Direction,
                "conversation" => tau_proto::PeerMessageReviewAllow::Conversation,
                _ => return Err("unknown approval scope".to_owned()),
            };
            tau_proto::PeerMessageReviewAction::Approve { allow, notice }
        };
        host.decide_peer_review(
            conversation_id,
            source,
            action,
            call.id.clone(),
            visible_tool_name.clone(),
            call.tool_type,
        )
    });
    match result {
        Ok(()) => {}
        Err(error) => {
            display.status = tau_proto::ToolUseStatus::Error;
            display.status_text = error.lines().next().unwrap_or("err").to_owned();
            host.finish_tool_with_display_error(
                conversation_id,
                call.id.clone(),
                visible_tool_name,
                call.tool_type,
                "review-release-rejected".to_owned(),
                Some(
                    tau_proto::ToolOutput::new()
                        .body(error)
                        .into_cbor()
                        .expect("valid review release diagnostic"),
                ),
                Some(display),
            )
        }
    }
    Ok(())
}

/// Reports retained delivery without claiming current recipient liveness.
#[cfg(test)]
pub(super) fn already_delivered_receipt() -> CborValue {
    CborValue::Map(vec![
        (
            CborValue::Text("status".to_owned()),
            CborValue::Text("already_delivered".to_owned()),
        ),
        (
            CborValue::Text("receipt".to_owned()),
            CborValue::Text("retained".to_owned()),
        ),
        (
            CborValue::Text("new_message".to_owned()),
            CborValue::Bool(false),
        ),
    ])
}
