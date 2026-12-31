//! Preserve the native product wire contract without entering the client
//! pool.
use std::time::SystemTime;

use serde::de;
use serde_json::value::RawValue;
use serde_json::{Value, json};
use tau_provider::retry_policy::{RetryClass, classify_error_code};
use tokio_tungstenite::WebSocketStream;

use super::{CanonicalIdentifierFamily, RequestRejectionReason, ws};
use crate::ResolvedConfig;

/// Establish a fresh, policy-bound pair. Expose only status and retry delay on
/// upgrade failure.
pub async fn connect(
    config: &ResolvedConfig,
    thread: &str,
    network: &tau_provider::OutboundNetworkPolicy,
) -> Result<WebSocketStream<reqwest::Upgraded>, (u16, Option<u64>)> {
    ws::connect_relay(config.wire(), thread, network).await
}

// Decode only routing and action authority. Derived structs reject duplicate
// fields; a generic map could validate the last model and dispatch the first.
// Leave native context and tool schemas on the wire in their original form.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Create<'a> {
    /// Standard WebSocket operation.
    #[serde(rename = "type")]
    kind: &'a str,
    /// The caller checks this against the export before dial or reuse.
    model: &'a str,
    /// Must match both handshake identities.
    prompt_cache_key: &'a str,
    /// Closed set of per-create routing metadata.
    client_metadata: Metadata<'a>,
    /// Standard session state stays on the dedicated connection.
    store: bool,
    /// Opaque replay items and local tool results.
    #[serde(borrow)]
    input: Vec<&'a RawValue>,
    /// Client-owned actions only.
    #[serde(default)]
    tools: Vec<Kind<'a>>,
    /// Standard selection, never a hosted tool override.
    tool_choice: Option<&'a str>,
    /// Optional prewarm switch.
    generate: Option<bool>,
    /// Native inference controls are interpreted at the endpoints.
    parallel_tool_calls: Option<bool>,
    reasoning: Option<de::IgnoredAny>,
    text: Option<de::IgnoredAny>,
    include: Option<de::IgnoredAny>,
    context_management: Option<de::IgnoredAny>,
    previous_response_id: Option<&'a str>,
}
#[derive(serde::Deserialize)]
struct Kind<'a> {
    /// Standard item or action discriminator.
    #[serde(rename = "type")]
    kind: Option<&'a str>,
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Metadata<'a> {
    /// Native caller name.
    originator: &'a str,
    /// No service tier or alternative route.
    #[serde(rename = "x-codex-routing-hint")]
    routing_hint: &'a str,
    /// Only the native string marker is valid, including on chained turns.
    #[serde(
        default,
        deserialize_with = "lite_marker",
        rename = "ws_request_header_x_openai_internal_codex_responses_lite"
    )]
    lite: bool,
}

fn lite_marker<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    match <&str as serde::Deserialize>::deserialize(deserializer)? {
        "true" => Ok(true),
        _ => Err(de::Error::custom("invalid Lite marker")),
    }
}

/// Lite may prepend a full catalog or a chained declaration delta.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct AdditionalTools<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    role: &'a str,
    tools: Vec<Kind<'a>>,
}

fn local_tools(tools: &[Kind<'_>]) -> bool {
    tools
        .iter()
        .all(|tool| matches!(tool.kind, Some("function" | "custom")))
}

impl Create<'_> {
    fn valid_tools(&self, lite_models: &[tau_proto::ModelName]) -> Option<()> {
        let mut history = self.input.iter();
        if self.client_metadata.lite {
            if !lite_models.iter().any(|model| model.as_str() == self.model)
                || self.parallel_tool_calls != Some(false)
                || !self.tools.is_empty()
            {
                return None;
            }
            let declares = history.clone().next().is_some_and(|first| {
                serde_json::from_str::<Kind<'_>>(first.get())
                    .is_ok_and(|item| item.kind == Some("additional_tools"))
            });
            if self.previous_response_id.is_none() || declares {
                let prefix: AdditionalTools<'_> =
                    serde_json::from_str(history.next()?.get()).ok()?;
                if prefix.kind != "additional_tools"
                    || prefix.role != "developer"
                    || !local_tools(&prefix.tools)
                {
                    return None;
                }
            }
        } else {
            local_tools(&self.tools).then_some(())?;
        }
        for item in history {
            let item: Kind<'_> = serde_json::from_str(item.get()).ok()?;
            if item.kind == Some("additional_tools") {
                return None;
            }
        }
        Some(())
    }
}

/// Return the requested model only for native creates within the Lite grant.
#[must_use]
pub fn create_model<'a>(
    text: &'a str,
    thread: &str,
    lite_models: &[tau_proto::ModelName],
) -> Option<&'a str> {
    let body: Create<'_> = serde_json::from_str(text).ok()?;
    (body.kind == "response.create"
        && !body.store
        && body.prompt_cache_key == thread
        && body.client_metadata.originator == "tau"
        && body.client_metadata.routing_hint == format!("model={}", body.model)
        && matches!(body.tool_choice, None | Some("auto" | "none"))
        && body.valid_tools(lite_models).is_some())
    .then_some(body.model)
}

/// Keep only known classification and retry evidence, even across repeated
/// hops.
#[must_use]
pub fn sanitized_failure(event: &Value) -> Value {
    sanitized_failure_at(event, SystemTime::now())
}

/// Sanitize relative to a single observation time.
pub(super) fn sanitized_failure_at(event: &Value, now: SystemTime) -> Value {
    let failed = event["type"] == "response.failed";
    let retry = if failed {
        super::failed_response_retry_hint(event, now)
    } else {
        super::stream_error_retry_hint(event, now)
    };
    let classified = CanonicalIdentifierFamily::from_provider_event(event).classified();
    let code = classified.filter(|code| {
        classify_error_code(code) != RetryClass::Unknown
            || RequestRejectionReason::from_code(Some(code)).is_some()
            || matches!(
                *code,
                "context_length_exceeded"
                    | "compaction_not_supported"
                    | "unsupported_compaction"
                    | "upgrade_required"
                    | "websocket_connection_limit_reached"
                    | "previous_response_not_found"
                    | "previous_response_id_not_found"
                    | "invalid_previous_response_id"
            )
    });
    let mut error = if super::event_request_rejection(event, classified)
        == Some(RequestRejectionReason::RequestBlocked)
    {
        // Reconstruct the fixed signature without forwarding provider prose.
        json!({"code":"invalid_request_error","type":"invalid_request_error",
            "message":"Request blocked.","param":null})
    } else {
        json!({"code":code,"message":"upstream failed"})
    };
    if let Some(delay) = retry {
        // Whole wire seconds must not shorten a fractional HTTP-date delay.
        let seconds = delay
            .as_secs()
            .saturating_add(u64::from(delay.subsec_nanos() != 0));
        error["headers"] = json!({"retry-after":seconds});
    }
    let mut clean = json!({"type":event["type"]});
    if let Some(status) = event.get("status") {
        // Invalid status disqualifies model_not_found; absence does not.
        clean["status"] = json!(status.as_u64());
    }
    if failed {
        clean["response"]["error"] = error;
    } else if event["type"] == "error" {
        clean["error"] = error;
    } else {
        clean["response"]["incomplete_details"] = json!({"reason":"incomplete"});
    }
    let mut accounting = super::StreamState::new();
    super::apply_terminal_accounting(&mut accounting, event);
    if let Some(id) = accounting.response_id {
        clean["response"]["id"] = Value::String(id);
    }
    if let Some(input) = accounting.input_tokens {
        clean["response"]["usage"]["input_tokens"] = input.into();
    }
    if let Some(output) = accounting.output_tokens {
        clean["response"]["usage"]["output_tokens"] = output.into();
    }
    if let Some(read) = accounting.cached_tokens {
        clean["response"]["usage"]["input_tokens_details"]["cached_tokens"] = read.into();
    }
    if let Some(write) = accounting.cache_write_tokens {
        clean["response"]["usage"]["input_tokens_details"]["cache_write_tokens"] = write.into();
    }
    // Downstream forwarding meters also count reasoning samples, which
    // are not part of the client's terminal token accounting.
    if let Some(reasoning) = event["response"]
        .get("usage")
        .or_else(|| event.get("usage"))
        .and_then(|usage| usage["output_tokens_details"]["reasoning_tokens"].as_u64())
    {
        clean["response"]["usage"]["output_tokens_details"]["reasoning_tokens"] = reasoning.into();
    }
    clean
}
