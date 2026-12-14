//! Public named-service metadata. No private route or credential belongs here.
use serde::{Deserialize, Serialize};

/// Broker selector for a portable provider profile name.
pub fn service_name(export: &str) -> Option<String> {
    tau_proto::ProviderName::try_new(export).ok()?;
    let name = format!("tau-provider-{export}");
    (name.len() <= 128
        && export
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')))
    .then_some(name)
}

/// JSON descriptor for the streaming Chat Completions service.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatDescriptor {
    /// Descriptor schema version (1).
    pub version: u32,
    /// Client wire protocol (`chat_completions`).
    pub protocol: String,
    /// Export ceiling; also set the generated profile's explicit default.
    pub max_output_tokens: u32,
    /// Public model settings, directly usable in a keyless profile.
    pub models: Vec<ChatModel>,
}

/// Safe subset of model settings for the receiving client.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatModel {
    /// Upstream wire ID without the operator's provider prefix.
    pub id: tau_proto::ModelName,
    /// Model context size in tokens.
    pub context_window: tau_proto::TokenCount,
    /// Optional input capability.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_input_tokens: Option<tau_proto::TokenCount>,
    /// Effective request ceiling after applying route and export caps.
    pub max_output_tokens: u32,
    /// Compatible function calling modes.
    pub supported_tool_types: Vec<tau_proto::ToolType>,
    /// Whether multiple calls may occur in one assistant response.
    pub supports_parallel_tool_calls: bool,
    /// Built-in Chat Completions compatibility flags, without cache controls.
    pub compat: serde_json::Value,
}

/// ChatGPT Responses WebSocket service, with no output-cap claim.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatGptDescriptor {
    /// Descriptor schema version (1).
    pub version: u32,
    /// Client wire protocol (`chatgpt`).
    pub protocol: String,
    /// Exact wire names from the built-in standard Responses catalog.
    pub models: Vec<tau_proto::ModelName>,
    /// Subset that also accepts Responses Lite. Older grants are Standard only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lite_models: Vec<tau_proto::ModelName>,
}
