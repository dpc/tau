//! Preserve the native product wire contract without entering the client
//! pool.
use std::borrow::Cow;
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

// Inspect only fields that can exercise a grant. Derived structs reject
// duplicate authority fields rather than leaving their precedence to upstream.
// The original text, not this projection, goes on the wire.
#[derive(serde::Deserialize)]
struct Create<'a> {
    /// Standard WebSocket operation.
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    /// Model to check against the export before dial or reuse.
    #[serde(borrow)]
    model: Cow<'a, str>,
    /// Optional service tier; only the normal tier is granted.
    #[serde(borrow)]
    service_tier: Option<Cow<'a, str>>,
    /// Optional native routing controls.
    #[serde(borrow)]
    client_metadata: Option<&'a RawValue>,
    /// Top-level tool declarations, when supplied.
    #[serde(borrow)]
    tools: Option<&'a RawValue>,
    /// Opaque prompt, inspected only for additional tool declarations.
    #[serde(borrow)]
    input: Option<&'a RawValue>,
}

#[derive(serde::Deserialize)]
struct Metadata<'a> {
    /// May name the granted model, but not override it or the service tier.
    #[serde(rename = "x-codex-routing-hint", borrow)]
    routing_hint: Option<Cow<'a, str>>,
    /// The native string marker opts into Lite.
    #[serde(
        default,
        deserialize_with = "lite_marker",
        rename = "ws_request_header_x_openai_internal_codex_responses_lite"
    )]
    lite: bool,
}

fn lite_marker<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    match <Cow<'_, str> as serde::Deserialize>::deserialize(deserializer)?.as_ref() {
        "true" => Ok(true),
        _ => Err(de::Error::custom("invalid Lite marker")),
    }
}

#[derive(serde::Deserialize)]
struct ToolKind<'a> {
    /// Tool to check against the allowed set of local actions.
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
}

/// Determine whether an input object declares tools, without validating other
/// input items.
struct DeclaresTools(bool);

impl<'de> serde::Deserialize<'de> for DeclaresTools {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Field {
            Type,
            #[serde(other)]
            Other,
        }

        struct Item;
        impl<'de> de::Visitor<'de> for Item {
            type Value = DeclaresTools;

            fn expecting(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                fmt.write_str("an input object")
            }

            fn visit_map<M: de::MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut saw_type = false;
                let mut declares_tools = false;
                while let Some(field) = map.next_key()? {
                    match field {
                        Field::Type => {
                            let raw: &RawValue = map.next_value()?;
                            let kind = raw.get();
                            let declares = kind == r#""additional_tools""#
                                || (kind.contains('\\')
                                    && serde_json::from_str::<String>(kind)
                                        .is_ok_and(|value| value == "additional_tools"));
                            if saw_type && (declares_tools || declares) {
                                return Err(de::Error::duplicate_field("type"));
                            }
                            saw_type = true;
                            declares_tools = declares;
                        }
                        Field::Other => {
                            map.next_value::<de::IgnoredAny>()?;
                        }
                    }
                }
                Ok(DeclaresTools(declares_tools))
            }
        }

        deserializer.deserialize_map(Item)
    }
}

#[derive(serde::Deserialize)]
struct AdditionalTools<'a> {
    /// Tool declarations embedded in a native input item.
    #[serde(borrow)]
    tools: Option<&'a RawValue>,
}

fn local_tools(tools: Option<&RawValue>) -> Option<()> {
    if let Some(tools) = tools {
        let declarations: Vec<ToolKind<'_>> = serde_json::from_str(tools.get()).ok()?;
        for tool in declarations {
            matches!(tool.kind.as_ref(), "function" | "custom").then_some(())?;
        }
    }
    Some(())
}

fn local_input_item(item: &RawValue) -> Option<()> {
    if item.get().starts_with('{') && serde_json::from_str::<DeclaresTools>(item.get()).ok()?.0 {
        let declaration: AdditionalTools<'_> = serde_json::from_str(item.get()).ok()?;
        local_tools(declaration.tools)?;
    }
    Some(())
}

impl Create<'_> {
    fn valid_tools(&self) -> Option<()> {
        local_tools(self.tools)?;
        if let Some(input) = self.input {
            if input.get().starts_with('[') {
                for item in serde_json::from_str::<Vec<&RawValue>>(input.get()).ok()? {
                    local_input_item(item)?;
                }
            } else {
                local_input_item(input)?;
            }
        }
        Some(())
    }
}

/// Return the requested model only if the create stays within native relay
/// authority.
#[must_use]
pub fn create_model<'a>(
    text: &'a str,
    lite_models: &[tau_proto::ModelName],
) -> Option<Cow<'a, str>> {
    // The WebSocket create envelope is an object, not positional fields.
    text.trim_start().starts_with('{').then_some(())?;
    let body: Create<'_> = serde_json::from_str(text).ok()?;
    if body.kind != "response.create"
        || !matches!(body.service_tier.as_deref(), None | Some("default"))
    {
        return None;
    }
    if let Some(raw) = body
        .client_metadata
        .filter(|raw| raw.get().starts_with('{'))
    {
        let metadata: Metadata<'_> = serde_json::from_str(raw.get()).ok()?;
        let overrides_route = metadata
            .routing_hint
            .as_deref()
            .is_some_and(|hint| hint.strip_prefix("model=") != Some(body.model.as_ref()));
        let ungranted_lite =
            metadata.lite && !lite_models.iter().any(|model| model.as_str() == body.model);
        if overrides_route || ungranted_lite {
            return None;
        }
    }
    body.valid_tools()?;
    Some(body.model)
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
