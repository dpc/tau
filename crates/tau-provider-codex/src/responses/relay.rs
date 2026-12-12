//! Preserve the standard product wire contract without entering the client
//! pool.
use std::time::SystemTime;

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
    /// No Lite or private header injection.
    client_metadata: Metadata<'a>,
    /// Standard session state stays on the dedicated connection.
    store: bool,
    /// Opaque replay items and local tool results.
    input: Vec<Kind<'a>>,
    /// Client-owned actions only.
    #[serde(default)]
    tools: Vec<Kind<'a>>,
    /// Standard selection, never a hosted tool override.
    tool_choice: Option<&'a str>,
    /// Optional prewarm switch.
    generate: Option<bool>,
    /// Native inference controls are interpreted at the endpoints.
    parallel_tool_calls: Option<bool>,
    reasoning: Option<serde::de::IgnoredAny>,
    text: Option<serde::de::IgnoredAny>,
    include: Option<serde::de::IgnoredAny>,
    context_management: Option<serde::de::IgnoredAny>,
    previous_response_id: Option<serde::de::IgnoredAny>,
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
}

/// Return the requested model only for standard-mode native creates.
#[must_use]
pub fn create_model<'a>(text: &'a str, thread: &str) -> Option<&'a str> {
    let body: Create<'_> = serde_json::from_str(text).ok()?;
    (body.kind == "response.create"
        && !body.store
        && body.prompt_cache_key == thread
        && body.client_metadata.originator == "tau"
        && body.client_metadata.routing_hint == format!("model={}", body.model)
        && body
            .input
            .iter()
            .all(|item| item.kind != Some("additional_tools"))
        && matches!(body.tool_choice, None | Some("auto" | "none"))
        && body
            .tools
            .iter()
            .all(|tool| matches!(tool.kind, Some("function" | "custom"))))
    .then_some(body.model)
}

/// Keep only known classification and retry evidence, even across repeated
/// hops.
#[must_use]
pub fn sanitized_failure(event: &Value) -> Value {
    let failed = event["type"] == "response.failed";
    let retry = if failed {
        super::failed_response_retry_hint(event, SystemTime::now())
    } else {
        super::stream_error_retry_hint(event, SystemTime::now())
    };
    let code = CanonicalIdentifierFamily::from_provider_event(event)
        .classified()
        .filter(|code| {
            classify_error_code(code) != RetryClass::Unknown
                || RequestRejectionReason::from_code(Some(code)).is_some()
                || matches!(
                    *code,
                    "context_length_exceeded"
                        | "websocket_connection_limit_reached"
                        | "previous_response_not_found"
                        | "previous_response_id_not_found"
                        | "invalid_previous_response_id"
                )
        });
    let mut error = json!({"code":code,"message":"upstream failed"});
    if let Some(delay) = retry {
        error["headers"] = json!({"retry-after":delay.as_secs()});
    }
    let mut clean = json!({"type":event["type"]});
    if let Some(status) = event["status"].as_u64() {
        clean["status"] = json!(status);
    }
    let response = &event["response"];
    if failed {
        clean["response"]["error"] = error;
    } else if event["type"] == "error" {
        clean["error"] = error;
    } else {
        clean["response"]["incomplete_details"] = json!({"reason":"incomplete"});
    }
    for key in ["id", "usage"] {
        if let Some(value) = response.get(key).or_else(|| event.get(key)) {
            clean["response"][key] = value.clone();
        }
    }
    clean
}
