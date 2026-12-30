//! Extension-owned Chat Completions profiles, publication, sampling, and
//! events.

use std::collections::BTreeMap;
use std::num::{NonZeroU32, NonZeroU64};

use serde::{Deserialize, Serialize};
use tau_proto::{ModelName, NativeReasoningEffort, TokenCount};
use tau_provider::local_summary_compaction::{
    Config as SummaryCompactionConfig, ConfigError as SummaryCompactionConfigError,
};

/// Default context window advertised by configured compatible models.
const DEFAULT_CONTEXT_WINDOW: TokenCount = TokenCount::new(128_000);

/// Closed validation reason for a capability this backend cannot send.
pub(super) const UNSUPPORTED_HOSTED_TOOL_CAPABILITIES: &str = "Chat Completions and OpenRouter do not support hosted_tool_capabilities; remove the declaration";

/// Closed validation reason for an unusable TCP endpoint.
pub(super) const INVALID_TCP_BASE_URL: &str = "Chat Completions models require an absolute HTTP(S) base_url without a query or fragment for TCP";

/// One serialized Chat Completions-compatible provider profile.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatCompletionsProvider {
    /// Positive semantic-output idle seconds from dispatch, including headers.
    /// Defaults to 300; accepted assistant output renews this limit, but never
    /// the independent thirty-minute absolute request deadline.
    #[serde(
        default = "default_application_idle_timeout_secs",
        skip_serializing_if = "is_default_application_idle_timeout"
    )]
    pub application_idle_timeout_secs: NonZeroU32,
    /// Startup-frozen private scalar diagnostics, independent of exact
    /// captures.
    #[serde(
        default,
        skip_serializing_if = "tau_provider::cache_diagnostic::CacheDiagnostics::is_metadata"
    )]
    pub cache_diagnostics: tau_provider::cache_diagnostic::CacheDiagnostics,
    /// Base URL without `/chat/completions`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub base_url: String,
    /// Connect exclusively over this absolute Unix socket instead of TCP.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unix_socket: Option<std::path::PathBuf>,
    /// Optional bearer token.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub api_key: String,
    /// Models published under the profile namespace.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<ChatCompletionsModel>,
    /// Provider-wide model tags.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<tau_proto::ModelTag>,
    /// Requested output-token limit, or zero to omit.
    #[serde(
        default = "default_max_output_tokens",
        skip_serializing_if = "is_default_max_output_tokens"
    )]
    pub max_output_tokens: u32,
    /// Non-standard, non-conflicting request members.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra_body: BTreeMap<String, serde_json::Value>,
    /// Optional OpenAI-compatible request controls.
    #[serde(default)]
    pub compat: ChatCompletionsCompat,
}

/// One configured compatible model.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatCompletionsModel {
    /// Upstream wire model id.
    pub id: ModelName,
    /// Optional display label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Total model context window.
    #[serde(default = "default_context_window")]
    pub context_window: TokenCount,
    /// Optional maximum legal input tokens for this route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_input_tokens: Option<TokenCount>,
    /// Optional maximum output capability for this model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<NonZeroU32>,
    /// Extra inference request members, overriding provider defaults by key.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra_body: BTreeMap<String, serde_json::Value>,
    /// Inference overrides keyed by the resolved native reasoning selector.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub effort_overrides: BTreeMap<NativeReasoningEffort, ChatCompletionsEffortOverride>,
    /// Optional model-level wire compatibility override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compat: Option<ChatCompletionsCompat>,
    /// Model-specific tags.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<tau_proto::ModelTag>,
    /// Tool definition kinds accepted by this exact configured route.
    #[serde(
        default = "function_tool_types",
        skip_serializing_if = "is_function_tool_types"
    )]
    pub supported_tool_types: Vec<tau_proto::ToolType>,
    /// Must be empty: Chat Completions cannot send provider-hosted tools.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hosted_tool_capabilities: Vec<tau_proto::ProviderHostedToolCapability>,
    /// Input modalities accepted by this exact configured route.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub input_modalities: Vec<tau_proto::InputModality>,
    /// Modalities accepted in native Function tool-result content by this
    /// route.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_result_modalities: Vec<tau_proto::InputModality>,
    /// Optional per-request bounds for this exact route. Grants no modalities.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_limits: Option<tau_provider_chat_completions::ImageLimits>,
    /// Whether this model may produce multiple Function calls in one turn.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub supports_parallel_tool_calls: bool,
    /// Optional independent overrides for Tau-owned summary compaction limits.
    ///
    /// Absence or an empty object inherits ordinary request output policy.
    /// The context window controls support and explicit-override validation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_summary_compaction: Option<LocalSummaryCompactionConfig>,
    /// Optional operator-declared runtime cache contract for this exact model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_contract: Option<crate::ProviderCacheContract>,
    /// Estimated USD price per million uncached input tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub est_uncached_input_cost_1m_usd: Option<tau_proto::EstimatedUsdPerMillion>,
    /// Estimated USD price per million provider-reported cached input tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub est_cached_input_cost_1m_usd: Option<tau_proto::EstimatedUsdPerMillion>,
    /// Estimated USD price per million provider cache-write tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub est_cache_write_input_cost_1m_usd: Option<tau_proto::EstimatedUsdPerMillion>,
    /// Estimated USD price per million output tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub est_output_cost_1m_usd: Option<tau_proto::EstimatedUsdPerMillion>,
    /// Estimated USD storage price per million provider cache token-hours.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub est_cache_storage_cost_1m_token_hour_usd:
        Option<tau_proto::EstimatedUsdPerMillionTokenHours>,
}

/// Independent optional limits for Tau-owned summary compaction.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalSummaryCompactionConfig {
    /// Optional maximum requested summary output tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<NonZeroU32>,
    /// Optional maximum accepted summary output size in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_bytes: Option<NonZeroU64>,
}

impl LocalSummaryCompactionConfig {
    /// Validate explicit overrides against the model window while retaining
    /// ordinary output policy when no summary token override is supplied.
    pub(crate) fn validated_for(
        self,
        model_context_window: TokenCount,
    ) -> Result<
        Option<tau_provider_chat_completions::LocalSummaryCompactionConfig>,
        SummaryCompactionConfigError,
    > {
        tau_provider_chat_completions::LocalSummaryCompactionConfig::with_overrides(
            model_context_window.get(),
            self.max_output_tokens,
            self.max_output_bytes,
        )
    }
}

impl ChatCompletionsModel {
    /// Share one disclosure decision between publication, resolution and
    /// adapter lowering, including retained history after a route switch.
    pub(crate) fn supports_image_tool_results(&self, provider: &ChatCompletionsProvider) -> bool {
        !is_toolless_openai_route(provider, self)
            && self
                .supported_tool_types
                .contains(&tau_proto::ToolType::Function)
            && self
                .input_modalities
                .contains(&tau_proto::InputModality::Image)
            && self
                .tool_result_modalities
                .contains(&tau_proto::InputModality::Image)
    }

    /// Apply the model capability to the provider-wide output policy.
    pub(crate) fn requested_output_tokens(&self, policy_cap: u32) -> u32 {
        if policy_cap == 0 {
            return 0;
        }
        self.max_output_tokens
            .map_or(policy_cap, |capability| policy_cap.min(capability.get()))
    }

    /// Validate this model's optional summary limits against its sole context
    /// window.
    pub(crate) fn validate_local_summary_compaction(
        &self,
    ) -> Result<(), SummaryCompactionConfigError> {
        if let Some(config) = self.local_summary_compaction {
            config.validated_for(self.context_window)?;
        }
        Ok(())
    }
}

/// Optional changes to the generation request for one reasoning selector.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatCompletionsEffortOverride {
    /// Narrow the provider's nonzero output policy for this request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<NonZeroU32>,
    /// Extra inference request members, overriding provider and model defaults.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra_body: BTreeMap<String, serde_json::Value>,
}

/// Resolve an explicit profile or the generic no-byte-cap fallback.
pub(crate) fn resolved_local_summary_compaction(
    override_config: Option<LocalSummaryCompactionConfig>,
    model: &ChatCompletionsModel,
) -> Option<SummaryCompactionConfig> {
    let config = match override_config {
        Some(config) => config
            .validated_for(model.context_window)
            .expect("validated provider profile must retain valid summary limits"),
        None => SummaryCompactionConfig::default_for(model.context_window.get()),
    };
    model.max_output_tokens.map_or(config, |capability| {
        config.and_then(|config| {
            config.capped_output_tokens(TokenCount::new(u64::from(capability.get())))
        })
    })
}

/// Built-in default estimated prices for compatible models whose profile omits
/// explicit pricing, keyed by wire model id.
///
/// This mirrors how the ChatGPT/Codex provider special-cases its own model
/// names: a known id publishes provider pricing even without profile fields,
/// while unknown ids keep the central GPT-5.5-equivalent fallback. Explicit
/// profile `est_*` fields always take precedence over this table.
fn builtin_estimated_prices(
    model: &ModelName,
) -> Option<(
    tau_proto::EstimatedUsdPerMillion,
    tau_proto::EstimatedUsdPerMillion,
    tau_proto::EstimatedUsdPerMillion,
)> {
    let (uncached, cached, output) = match model.as_str() {
        // Audited 2026-09-29: the retired V4 alias routes to V4.1 Flash.
        // Conservative PEAK estimates, not time-of-day billing:
        // <https://api-docs.deepseek.com/quick_start/pricing>.
        "deepseek-v4-flash" => (300_000, 6_000, 1_200_000),
        _ => return None,
    };
    Some((
        tau_proto::EstimatedUsdPerMillion::from_micro_usd(uncached),
        tau_proto::EstimatedUsdPerMillion::from_micro_usd(cached),
        tau_proto::EstimatedUsdPerMillion::from_micro_usd(output),
    ))
}

/// Serialized OpenAI-compatible request controls.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatCompletionsCompat {
    /// Accept per-request JSON Schema response formats on tool-free inference.
    #[serde(default, skip_serializing_if = "is_false")]
    pub json_schema: bool,
    /// Request Renference's Lark constraint on Scheme exec.code.
    #[serde(default, skip_serializing_if = "is_false")]
    pub scheme_exec_grammar: bool,
    /// Request streamed usage.
    #[serde(default, skip_serializing_if = "is_false")]
    pub stream_options: bool,
    /// Emit `parallel_tool_calls` when tools exist.
    #[serde(default, skip_serializing_if = "is_false")]
    pub parallel_tool_calls: bool,
    /// Emit `tool_choice` when Tau must select automatic or disabled tool use.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub tool_choice: bool,
    /// Exact OpenAI prompt-cache controls accepted by this route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openai_prompt_cache: Option<OpenAiPromptCache>,
    /// Exact reasoning-effort capability and wire spelling for this route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ChatCompletionsReasoningEffort>,
    /// Assistant reasoning fields emitted during transcript replay.
    #[serde(
        default,
        skip_serializing_if = "ChatCompletionsReasoningReplay::is_reasoning_content"
    )]
    pub reasoning_replay: ChatCompletionsReasoningReplay,
    /// Reject historical system/developer messages after the leading system
    /// prompt.
    #[serde(default, skip_serializing_if = "is_false")]
    pub single_initial_system_message: bool,
    /// Use `max_completion_tokens`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub max_completion_tokens: bool,
    /// Explicit provider cache usage response schema, requiring streamed usage.
    #[serde(default, skip_serializing_if = "CacheUsageCompat::is_none")]
    pub cache_usage: CacheUsageCompat,
}

impl Default for ChatCompletionsCompat {
    fn default() -> Self {
        Self::without_optional_controls()
    }
}

/// Exact reasoning efforts and extended-level spelling accepted by one route.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatCompletionsReasoningEffort {
    /// Exact portable-intensity cut points and native levels.
    pub mapping: Vec<tau_proto::ReasoningEffortBand>,
    /// Wire emission and spelling policy.
    pub wire: ChatCompletionsReasoningEffortWire,
}

/// Provider-specific emission and spelling for Tau reasoning effort.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatCompletionsReasoningEffortWire {
    /// Collapse `xhigh` and `max` to OpenAI's `high`.
    OpenAi,
    /// Preserve extended spellings such as `xhigh` instead of folding to
    /// `high`.
    Literal,
    /// Publish the configured effective effort without sending a wire field.
    Omit,
}

/// Assistant reasoning fields emitted during semantic transcript replay.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatCompletionsReasoningReplay {
    /// Emit the established OpenAI-compatible `reasoning_content` field.
    #[default]
    ReasoningContent,
    /// Emit the current vLLM assistant-schema `reasoning` field.
    Reasoning,
    /// Emit both aliases for servers whose Qwen template accepts either shape.
    Both,
}

impl ChatCompletionsReasoningReplay {
    /// Returns whether serialization can omit the default replay policy.
    fn is_reasoning_content(&self) -> bool {
        *self == Self::ReasoningContent
    }
}

/// Provider-specific cache usage wire schema enabled for a compatible route.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheUsageCompat {
    /// Ignore cache-specific response fields.
    #[default]
    None,
    /// Parse OpenAI-compatible cache read/write fields.
    OpenAi,
    /// Parse DeepSeek-compatible cache hit/miss fields.
    DeepSeek,
}

impl CacheUsageCompat {
    /// Return whether no cache usage schema is enabled.
    fn is_none(value: &Self) -> bool {
        matches!(value, Self::None)
    }
}

impl Default for ChatCompletionsProvider {
    fn default() -> Self {
        Self {
            application_idle_timeout_secs: default_application_idle_timeout_secs(),
            cache_diagnostics: Default::default(),
            base_url: String::new(),
            unix_socket: None,
            api_key: String::new(),
            models: Vec::new(),
            tags: Vec::new(),
            max_output_tokens: default_max_output_tokens(),
            extra_body: BTreeMap::new(),
            compat: ChatCompletionsCompat::default(),
        }
    }
}

impl ChatCompletionsProvider {
    /// Validate the route, model capabilities, and streaming compatibility.
    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        if let Some(path) = &self.unix_socket {
            tau_provider::OutboundNetworkPolicy::for_unix_socket(path.clone())
                .route_kind(&self.base_url)
                .map_err(|_| {
                    "unix_socket requires a Unix platform, an absolute path without NUL, and a plain HTTP base_url without userinfo, query, or fragment"
                })?;
        }
        self.compat.validate()?;
        if self.extra_body.contains_key("tool_argument_grammars")
            || self.models.iter().any(|model| {
                model.extra_body.contains_key("tool_argument_grammars")
                    || model
                        .effort_overrides
                        .values()
                        .any(|tier| tier.extra_body.contains_key("tool_argument_grammars"))
            })
        {
            return Err("tool_argument_grammars is reserved; use compat.scheme_exec_grammar");
        }
        if self.compat.json_schema && self.extra_body.contains_key("response_format") {
            return Err("json_schema conflicts with extra_body.response_format");
        }
        for (index, model) in self.models.iter().enumerate() {
            model
                .validate_local_summary_compaction()
                .map_err(|_| "invalid local summary compaction limits")?;
            if self.models[..index]
                .iter()
                .any(|candidate| candidate.id == model.id)
            {
                return Err("Chat Completions model ids must be unique");
            }
            if !model.hosted_tool_capabilities.is_empty() {
                return Err(UNSUPPORTED_HOSTED_TOOL_CAPABILITIES);
            }
            if !matches!(
                model.supported_tool_types.as_slice(),
                [] | [tau_proto::ToolType::Function]
            ) {
                return Err(
                    "Chat Completions supported_tool_types must be omitted, empty, or [function]",
                );
            }
            if model.supports_parallel_tool_calls && model.supported_tool_types.is_empty() {
                return Err("parallel tool calls require Function tool support");
            }
            for modalities in [&model.input_modalities, &model.tool_result_modalities] {
                if !matches!(
                    modalities.as_slice(),
                    [] | [tau_proto::InputModality::Text]
                        | [
                            tau_proto::InputModality::Text,
                            tau_proto::InputModality::Image
                        ]
                ) {
                    return Err("modalities must be omitted, [text], or [text, image]");
                }
            }
            let accepts_image_input = model
                .input_modalities
                .contains(&tau_proto::InputModality::Image);
            let accepts_image_tool_results = model
                .tool_result_modalities
                .contains(&tau_proto::InputModality::Image);
            if accepts_image_input != accepts_image_tool_results {
                return Err(
                    "Chat Completions image input and tool-result modalities must be declared together",
                );
            }
            if model.compat.as_ref().unwrap_or(&self.compat).json_schema
                && (self.extra_body.contains_key("response_format")
                    || model.extra_body.contains_key("response_format")
                    || model
                        .effort_overrides
                        .values()
                        .any(|tier| tier.extra_body.contains_key("response_format")))
            {
                return Err("json_schema conflicts with extra_body.response_format");
            }
            if let Some(compat) = &model.compat {
                compat.validate()?;
            }
        }
        if self.unix_socket.is_none()
            && !self.models.is_empty()
            && !valid_tcp_base_url(&self.base_url)
        {
            return Err(INVALID_TCP_BASE_URL);
        }
        Ok(())
    }
}

fn valid_tcp_base_url(base_url: &str) -> bool {
    // The backend appends a path to the raw string. Reject a query, fragment,
    // or surrounding characters that the URL parser would silently strip.
    base_url == base_url.trim_matches(|c| c <= ' ')
        && url::Url::parse(base_url).is_ok_and(|url| {
            matches!(url.scheme(), "http" | "https")
                && url.has_host()
                && url.query().is_none()
                && url.fragment().is_none()
        })
}

impl ChatCompletionsCompat {
    /// Compatibility defaults for routes without optional OpenAI controls.
    const fn without_optional_controls() -> Self {
        Self {
            json_schema: false,
            scheme_exec_grammar: false,
            stream_options: false,
            parallel_tool_calls: false,
            tool_choice: true,
            openai_prompt_cache: None,
            reasoning_effort: None,
            reasoning_replay: ChatCompletionsReasoningReplay::ReasoningContent,
            single_initial_system_message: false,
            max_completion_tokens: false,
            cache_usage: CacheUsageCompat::None,
        }
    }

    /// Controls used for OpenAI-compatible public endpoints.
    #[must_use]
    pub fn openai_defaults() -> Self {
        Self {
            json_schema: false,
            scheme_exec_grammar: false,
            stream_options: true,
            parallel_tool_calls: true,
            tool_choice: true,
            openai_prompt_cache: None,
            reasoning_effort: Some(ChatCompletionsReasoningEffort {
                mapping: crate::ReasoningEffortMapping::standard([
                    tau_proto::NativeReasoningEffort::None,
                    tau_proto::NativeReasoningEffort::Minimal,
                    tau_proto::NativeReasoningEffort::Low,
                    tau_proto::NativeReasoningEffort::Medium,
                    tau_proto::NativeReasoningEffort::High,
                ])
                .mapping,
                wire: ChatCompletionsReasoningEffortWire::OpenAi,
            }),
            reasoning_replay: ChatCompletionsReasoningReplay::ReasoningContent,
            single_initial_system_message: false,
            max_completion_tokens: true,
            cache_usage: CacheUsageCompat::OpenAi,
        }
    }

    /// Reject internally inconsistent route compatibility.
    ///
    /// The Chat Completions adapter always streams output, but compatible
    /// servers commonly require `stream_options.include_usage` before they
    /// append usage to that stream. A selected cache schema without this
    /// capability would make telemetry depend on undocumented server defaults.
    /// Omitted effort wire fields can represent only one fixed effective
    /// server-side effort.
    fn validate(&self) -> Result<(), &'static str> {
        if self.cache_usage != CacheUsageCompat::None && !self.stream_options {
            return Err("cache_usage requires stream_options");
        }
        if let Some(config) = &self.reasoning_effort {
            let mapping = crate::ReasoningEffortMapping {
                mapping: config.mapping.clone(),
            };
            if mapping.is_empty() || !mapping.is_valid() {
                return Err("reasoning_effort mapping must be non-empty and structurally valid");
            }
            if config.wire == ChatCompletionsReasoningEffortWire::Omit && mapping.len() != 1 {
                return Err("omitted reasoning_effort wire requires exactly one effective effort");
            }
            if config.wire == ChatCompletionsReasoningEffortWire::OpenAi
                && (config
                    .mapping
                    .iter()
                    .any(|band| band.level == tau_proto::NativeReasoningEffort::XHigh)
                    || config
                        .mapping
                        .iter()
                        .any(|band| band.level == tau_proto::NativeReasoningEffort::Max))
            {
                return Err(
                    "OpenAI reasoning_effort wire cannot publish collapsed xhigh or max levels",
                );
            }
        }
        Ok(())
    }
}

const fn default_context_window() -> TokenCount {
    DEFAULT_CONTEXT_WINDOW
}
fn function_tool_types() -> Vec<tau_proto::ToolType> {
    vec![tau_proto::ToolType::Function]
}
fn is_function_tool_types(tool_types: &Vec<tau_proto::ToolType>) -> bool {
    tool_types.as_slice() == [tau_proto::ToolType::Function]
}
const fn default_max_output_tokens() -> u32 {
    tau_provider_chat_completions::DEFAULT_MAX_OUTPUT_TOKENS
}
/// Preserve the backend's historical five-minute semantic idle limit.
const fn default_application_idle_timeout_secs() -> NonZeroU32 {
    tau_provider_chat_completions::DEFAULT_APPLICATION_IDLE_TIMEOUT_SECS
}
/// Omit the default so existing profiles retain their serialized shape.
fn is_default_application_idle_timeout(seconds: &NonZeroU32) -> bool {
    *seconds == default_application_idle_timeout_secs()
}
const fn default_true() -> bool {
    true
}
fn is_false(value: &bool) -> bool {
    !*value
}
fn is_true(value: &bool) -> bool {
    *value
}
fn is_default_max_output_tokens(value: &u32) -> bool {
    *value == default_max_output_tokens()
}

mod attempt;
mod openrouter;
mod prompt_cache;
mod sampling;
#[cfg(test)]
mod tests;

pub(super) use attempt::{PromptAttemptOutcome, models_for_provider, run_prompt_attempt};
pub(crate) use attempt::{
    is_toolless_openai_route, resolved_compat, validate_resolved_narrative_output,
};
pub(super) use openrouter::fetch_openrouter_models;
pub use openrouter::{OpenRouterDiscoveryError, OpenRouterProfile};
pub use prompt_cache::{
    OpenAiPromptCache, OpenAiPromptCacheBoundary, OpenAiPromptCacheMode, OpenAiPromptCacheOptions,
    OpenAiPromptCacheTtl,
};
