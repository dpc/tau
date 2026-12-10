//! Closed V2 actions for the independent two-daemon peer-routing fixture.

use std::time::Duration;

use tau_client::{ClientError, ClientHandle, ClientResult};
use tau_proto::{
    AgentPromptCreated, ContextItem, ContextRole, PeerMessageReviewAllow,
    PeerMessageReviewReference, ToolCallId, ToolResultStatus,
};

use super::{ScenarioActionV2, emit_tool_call, provider_texts};
use crate::ScenarioLaneV2;

/// Only peer-specific lanes may use the larger cutover scenario budget.
pub(super) fn is_peer_action(action: &ScenarioActionV2) -> bool {
    matches!(
        action,
        ScenarioActionV2::PeerTool { .. }
            | ScenarioActionV2::PeerToolResult { .. }
            | ScenarioActionV2::PeerReviewRelease { .. }
            | ScenarioActionV2::PeerReviewReleaseResult { .. }
    )
}

/// Validate one members-only tool or its immediately adjacent terminal.
pub(super) fn validate(
    lane: &ScenarioLaneV2,
    index: usize,
    action: &ScenarioActionV2,
) -> ClientResult<()> {
    let valid = match action {
        ScenarioActionV2::PeerTool {
            user_text,
            call_id,
            tool,
            arguments,
            pull_only,
            generation_from_offer,
        } => {
            !user_text.is_empty()
                && user_text.len() <= 128
                && (matches!(tool.as_str(), "session_connect" | "route" | "message") || tool == "exec" && [crate::scenario::EXEC_AGENT_MESSAGES, crate::scenario::EXEC_CONNECTED_MESSAGE].iter().any(|code| arguments == &serde_json::json!({"code":code})))
                && arguments.is_object()
                && arguments.to_string().len() <= 1024
                && (!pull_only || tool == "message" && arguments.get("delivery_delay").is_none())
                && !lane.actions[..index].iter().any(|earlier| {
                    matches!(earlier, ScenarioActionV2::PeerTool { call_id: prior, .. } if prior == call_id)
                })
                && matches!(
                    lane.actions.get(index + 1),
                    Some(ScenarioActionV2::PeerToolResult { call_id: next, .. }) if next == call_id
                )
                && generation_from_offer.as_ref().is_none_or(|offer| {
                    tool == "session_connect"
                        && arguments["operation"] == "revoke"
                        && arguments.get("generation").is_none()
                        && lane.actions[..index].iter().any(|earlier| {
                            matches!(earlier, ScenarioActionV2::PeerTool { call_id: prior, tool, arguments, .. }
                                if prior == offer && tool == "session_connect"
                                    && arguments["operation"] == "offer")
                        })
                })
        }
        ScenarioActionV2::PeerToolResult { call_id, .. } => index
            .checked_sub(1)
            .and_then(|prior| lane.actions.get(prior))
            .is_some_and(|previous| {
                matches!(previous, ScenarioActionV2::PeerTool { call_id: prior, .. } if prior == call_id)
            }),
        _ => false,
    };
    if valid {
        Ok(())
    } else {
        Err(ClientError::handler(
            "invalid closed peer-tool scenario action",
        ))
    }
}

/// Emit one real tool call, resolving revocation from the canonical transcript.
pub(super) fn emit(
    handle: &ClientHandle,
    prompt: &AgentPromptCreated,
    call_id: ToolCallId,
    tool: &str,
    mut arguments: serde_json::Value,
    pull_only: bool,
    generation_from_offer: Option<&ToolCallId>,
) -> ClientResult<()> {
    if tool == "route" && arguments["request"] == "$route-request" {
        let request = provider_texts(prompt, &[ContextRole::ToolData, ContextRole::User])
            .iter()
            .rev()
            .find_map(|text| {
                let (_, tail) = text.split_once("route reject(request=")?;
                serde_json::from_value::<tau_proto::ObservationId>(tail.split_once(')')?.0.into())
                    .ok()
            })
            .ok_or_else(|| {
                ClientError::handler("missing route request in the main's transcript")
            })?;
        arguments["request"] = request.to_string().into();
    }
    if tool == "route"
        && matches!(arguments["operation"].as_str(), Some("assign" | "reject"))
        && let Some(locator) = arguments["request"]
            .as_str()
            .and_then(|x| x.strip_prefix("native-request:"))
    {
        let id = native_request_id(prompt, locator)
            .ok_or_else(|| ClientError::handler("missing native request reference in context"))?;
        arguments["request"] =
            serde_json::to_value(id).map_err(|error| ClientError::handler(error.to_string()))?;
    }
    if let Some(offer) = generation_from_offer {
        let generation = prompt
            .context
            .flatten_iter()
            .find_map(|item| match item {
                ContextItem::ToolResult(result)
                    if result.call_id == *offer && result.status == ToolResultStatus::Success =>
                {
                    let consent = tau_proto::cbor_field(&result.output.raw, "local")?;
                    let offer = tau_proto::cbor_field(consent, "local")?;
                    tau_proto::cbor_text_field(offer, "generation")
                }
                _ => None,
            })
            .ok_or_else(|| ClientError::handler("missing exact successful offer generation"))?;
        arguments["generation"] = generation.into();
    }
    if pull_only {
        // Build the sentinel after decoding config, which rounds u64::MAX.
        arguments["delivery_delay"] = serde_json::json!(Duration::MAX);
    }
    emit_tool_call(
        handle,
        prompt,
        call_id,
        tool,
        tau_proto::json_to_cbor(&arguments),
    )
}

/// Resolve the exact live request advertised in an attributed native-route
/// notice.
pub(super) fn native_request_id(
    prompt: &AgentPromptCreated,
    locator: &str,
) -> Option<tau_proto::ObservationId> {
    let request = format!("I’d like a route to {locator}. Approve with route assign(request=");
    provider_texts(prompt, &[ContextRole::ToolData])
        .iter()
        .rev()
        .filter(|text| {
            tau_proto::SemanticEnvelope::AgentMessage
                .family()
                .matches_whole(text)
        })
        .find_map(|text| {
            let (_, tail) = text.split_once(&request)?;
            let (id, _) = tail.split_once(", purpose=")?;
            serde_json::from_value(serde_json::json!(id)).ok()
        })
}

/// Resolve a new hold from the main's review instruction, never from the body.
pub(super) fn release(
    handle: &ClientHandle,
    prompt: &AgentPromptCreated,
    call_id: ToolCallId,
    reference: Option<PeerMessageReviewReference>,
    allow: Option<PeerMessageReviewAllow>,
    override_body: bool,
) -> ClientResult<()> {
    let reference = reference
        .or_else(|| {
            provider_texts(prompt, &[ContextRole::System])
                .iter()
                .filter_map(|text| {
                    let (_, json) = text.split_once("message_release with reference ")?;
                    serde_json::Deserializer::from_str(json)
                        .into_iter::<PeerMessageReviewReference>()
                        .next()?
                        .ok()
                })
                .filter(|source| source.main_agent_id == prompt.agent_id)
                .max_by_key(|source| source.durable_event_seq)
        })
        .ok_or_else(|| ClientError::handler("missing new peer review reference on main"))?;
    let mut arguments = serde_json::json!({ "reference": reference });
    if let Some(allow) = allow {
        arguments["allow"] = serde_json::json!(allow);
    }
    if override_body {
        arguments["message"] = "forbidden rewrite".into();
    }
    emit_tool_call(
        handle,
        prompt,
        call_id,
        "message_release",
        tau_proto::json_to_cbor(&arguments),
    )
}
