//! Extension-owned public Responses profiles and finite attempt adapter.

use crate::report_sink::ProviderReportSink;
mod prompt_cache;
mod sampling;
#[cfg(test)]
mod tests;

#[cfg(test)]
use std::cell::RefCell;
use std::num::NonZeroU32;

pub use prompt_cache::{
    OpenAiPromptCache, OpenAiPromptCacheBoundary, OpenAiPromptCacheMode, OpenAiPromptCacheOptions,
    OpenAiPromptCacheTtl,
};
use serde::{Deserialize, Serialize};
use tau_proto::{ModelName, NativeReasoningEffort, ProviderModelInfo, ProviderName, TokenCount};
use tau_provider::local_summary_compaction::{
    Config as SummaryCompactionConfig, ConfigError as SummaryCompactionConfigError,
};
use tau_provider_grok::compact::Outcome as GrokCompactOutcome;
use tau_provider_grok::request::Request as GrokRequest;

use self::sampling::ResponsesResponseSampler;
use crate::OpenAiPromptCacheKey;

/// Disjoint request policy selected by the owning provider family.
#[derive(Clone, Copy)]
pub(crate) enum Route<'a> {
    /// Existing generic API-key Responses behavior.
    Generic,
    /// Native xAI route with its own model capabilities.
    Grok(&'a crate::GrokModel),
    /// Restricted public ChatGPT plan-sharing route.
    ChatGptPlan,
}

#[cfg(test)]
thread_local! {
    /// Values observed at the actual adapter call seam in the current test.
    static FORWARDED_DEBUG_CAPTURE_POLICY: RefCell<Vec<bool>> = const { RefCell::new(Vec::new()) };
    /// Operation handed to shared transport diagnostics, not the private body
    /// lowerer's operation.
    static FORWARDED_DIAGNOSTIC_OPERATION: RefCell<Vec<tau_proto::PromptOperation>> = const { RefCell::new(Vec::new()) };
}

/// One serialized generic public Responses provider profile.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResponsesProvider {
    /// Accepts standalone named function outputs for canonical tool data.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub standalone_tool_outputs: bool,
    /// Startup-frozen scalar diagnostics, independent of exact capture policy.
    #[serde(
        default,
        skip_serializing_if = "tau_provider::cache_diagnostic::CacheDiagnostics::is_metadata"
    )]
    pub cache_diagnostics: tau_provider::cache_diagnostic::CacheDiagnostics,
    /// Base URL without `/responses`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub base_url: String,
    /// Optional bearer credential.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub api_key: String,
    /// Explicitly configured models published under this namespace.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<ResponsesModel>,
    /// Provider-wide model tags.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<tau_proto::ModelTag>,
    /// Requested output-token limit, or zero to omit.
    #[serde(
        default = "default_max_output_tokens",
        skip_serializing_if = "is_default_max_output_tokens"
    )]
    pub max_output_tokens: u32,
    /// Explicit public Responses wire transport.
    #[serde(default)]
    pub transport: tau_provider_responses::Transport,
    /// Optional exact OpenAI-compatible controls shared by this route's models.
    #[serde(default, skip_serializing_if = "ResponsesCompat::is_default")]
    pub compat: ResponsesCompat,
}

impl ResponsesProvider {
    /// Validate every model-local reasoning-effort mapping.
    pub(crate) fn validate_reasoning_effort(&self) -> Result<(), &'static str> {
        if self.models.iter().any(|model| {
            model
                .reasoning_effort
                .as_ref()
                .is_some_and(|mapping| !mapping.is_valid())
        }) {
            return Err("reasoning_effort mapping must be structurally valid");
        }
        Ok(())
    }

    /// Validate every model's optional summary limits against its own context
    /// window.
    pub(crate) fn validate_local_summary_compaction(
        &self,
    ) -> Result<(), SummaryCompactionConfigError> {
        self.models
            .iter()
            .try_for_each(|model| match model.local_summary_compaction {
                Some(config) => config.validated_for(model.context_window).map(|_| ()),
                None => Ok(()),
            })
    }
}

/// One generic public Responses model configured by the user.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResponsesModel {
    /// Upstream model identifier.
    pub id: ModelName,
    /// Optional exact reasoning-effort mapping. Omission uses the standard full
    /// mapping, while an empty mapping disables reasoning-effort selection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<crate::ReasoningEffortMapping>,
    /// Optional model-specific public Responses wire compatibility override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compat: Option<ResponsesCompat>,
    /// Optional user-facing label.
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
    /// Model-specific tags.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<tau_proto::ModelTag>,
    /// Whether the model may issue several Function calls in one response.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub supports_parallel_tool_calls: bool,
    /// Optional independent overrides for Tau-owned summary compaction limits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_summary_compaction: Option<super::chat_completions::LocalSummaryCompactionConfig>,
    /// Optional operator-declared runtime cache contract for this exact model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_contract: Option<crate::ProviderCacheContract>,
    /// Estimated USD price per million uncached input tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub est_uncached_input_cost_1m_usd: Option<tau_proto::EstimatedUsdPerMillion>,
    /// Estimated USD price per million cached input tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub est_cached_input_cost_1m_usd: Option<tau_proto::EstimatedUsdPerMillion>,
    /// Estimated USD price per million cache-write input tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub est_cache_write_input_cost_1m_usd: Option<tau_proto::EstimatedUsdPerMillion>,
    /// Estimated USD price per million output tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub est_output_cost_1m_usd: Option<tau_proto::EstimatedUsdPerMillion>,
    /// Estimated USD storage price per million cache token-hours.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub est_cache_storage_cost_1m_token_hour_usd:
        Option<tau_proto::EstimatedUsdPerMillionTokenHours>,
}

impl ResponsesModel {
    /// Apply the model capability to the provider-wide output policy.
    fn requested_output_tokens(&self, policy_cap: u32) -> u32 {
        if policy_cap == 0 {
            return 0;
        }
        self.max_output_tokens
            .map_or(policy_cap, |capability| policy_cap.min(capability.get()))
    }
}

/// Serialized public Responses request controls.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResponsesCompat {
    /// Exact OpenAI prompt-cache controls accepted by this route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openai_prompt_cache: Option<OpenAiPromptCache>,
}

impl ResponsesCompat {
    /// Return whether no public Responses compatibility control is selected.
    fn is_default(value: &Self) -> bool {
        value.openai_prompt_cache.is_none()
    }
}

fn model_reasoning_effort(model: &ResponsesModel) -> tau_proto::ReasoningEffortCapability {
    model.reasoning_effort.as_ref().map_or_else(
        || crate::ReasoningEffortMapping::standard(NativeReasoningEffort::ALL).capability(),
        crate::ReasoningEffortMapping::capability,
    )
}

fn default_context_window() -> TokenCount {
    TokenCount::new(128_000)
}

fn default_max_output_tokens() -> u32 {
    8192
}

fn is_default_max_output_tokens(value: &u32) -> bool {
    *value == default_max_output_tokens()
}

fn default_true() -> bool {
    true
}

fn is_true(value: &bool) -> bool {
    *value
}

/// Publishes configured Responses models with the text/Function-only surface.
pub fn models_for_provider(
    provider_name: &ProviderName,
    provider: &ResponsesProvider,
) -> Vec<ProviderModelInfo> {
    provider
        .models
        .iter()
        .map(|model| {
            let mut tags = provider.tags.clone();
            for tag in &model.tags {
                if !tags.contains(tag) {
                    tags.push(tag.clone());
                }
            }
            // Profile tags cannot authorize an unsupported native wire shape.
            tags.retain(|tag| tag.as_str() != tau_proto::AUDIO_RESULTS_TAG);
            ProviderModelInfo {
                id: tau_proto::ModelId::new(provider_name.clone(), model.id.clone()),
                display_name: model.display_name.clone(),
                tags,
                hosted_tool_capabilities: Vec::new(),
                supported_tool_types: vec![tau_proto::ToolType::Function],
                input_modalities: Vec::new(),
                tool_result_modalities: Vec::new(),
                supports_parallel_tool_calls: model.supports_parallel_tool_calls,
                default_affinity: 0,
                context_window: model.context_window,
                max_input_tokens: model.max_input_tokens,
                max_output_tokens: model
                    .max_output_tokens
                    .map(|tokens| TokenCount::new(u64::from(tokens.get()))),
                efforts: model_reasoning_effort(model),
                verbosities: vec![tau_proto::Verbosity::Medium],
                thinking_summaries: vec![tau_proto::ThinkingSummary::Off],
                supports_compaction: false,
                supports_standalone_compaction: resolved_summary_config(model).is_some(),
                standalone_compaction_generation_negative: false,
                standalone_compaction_threshold: None,
                cache_policy: model.cache_contract.map(|contract| {
                    contract
                        .runtime_policy()
                        .expect("deserialized cache contract remains valid")
                }),
                est_uncached_input_cost_1m_usd: model.est_uncached_input_cost_1m_usd,
                est_cached_input_cost_1m_usd: model.est_cached_input_cost_1m_usd,
                est_cache_write_input_cost_1m_usd: model.est_cache_write_input_cost_1m_usd,
                est_output_cost_1m_usd: model.est_output_cost_1m_usd,
                est_cache_storage_cost_1m_token_hour_usd: model
                    .est_cache_storage_cost_1m_token_hour_usd,
            }
        })
        .collect()
}

/// Runs and samples one finite generic public Responses attempt.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn run_prompt_attempt<S: ProviderReportSink>(
    agent_prompt_id: &tau_proto::AgentPromptId,
    prompt: &tau_proto::AgentPromptCreated,
    provider: &ResponsesProvider,
    model: &ResponsesModel,
    debug_provider_requests: bool,
    writer: &mut S,
    is_canceled: &mut impl FnMut() -> bool,
    network: &tau_provider::OutboundNetworkPolicy,
    provider_attempt: tau_proto::ProviderAttempt,
) -> PromptAttemptOutcome {
    run_selected_prompt_attempt(
        agent_prompt_id,
        prompt,
        provider,
        model,
        Route::Generic,
        debug_provider_requests,
        writer,
        is_canceled,
        network,
        provider_attempt,
    )
}

/// Lower once for the selected owner while sharing finite transport and output
/// validation.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_selected_prompt_attempt<S: ProviderReportSink>(
    agent_prompt_id: &tau_proto::AgentPromptId,
    prompt: &tau_proto::AgentPromptCreated,
    provider: &ResponsesProvider,
    model: &ResponsesModel,
    route: Route<'_>,
    debug_provider_requests: bool,
    writer: &mut S,
    is_canceled: &mut impl FnMut() -> bool,
    network: &tau_provider::OutboundNetworkPolicy,
    provider_attempt: tau_proto::ProviderAttempt,
) -> PromptAttemptOutcome {
    let grok = match route {
        Route::Grok(model) => Some(model),
        _ => None,
    };
    let chatgpt_plan = matches!(route, Route::ChatGptPlan);
    if let Some(grok) = grok
        && prompt.operation == tau_proto::PromptOperation::StandaloneCompaction
    {
        return run_grok_compact(
            agent_prompt_id,
            prompt,
            provider,
            model,
            grok,
            debug_provider_requests,
            is_canceled,
            network,
            provider_attempt,
        );
    }
    let summary_config = resolved_summary_config(model);
    let compact_prompt = if prompt.operation == tau_proto::PromptOperation::StandaloneCompaction {
        if summary_config.is_none() {
            return invalid_compaction(
                agent_prompt_id,
                prompt,
                provider,
                "model context window is too small for summary compaction",
                false,
                provider_attempt,
            );
        }
        match materialize_summary_prompt(prompt) {
            Ok(compact) => Some(compact),
            Err(error) => {
                return invalid_compaction(
                    agent_prompt_id,
                    prompt,
                    provider,
                    error,
                    false,
                    provider_attempt,
                );
            }
        }
    } else {
        None
    };
    let effective_prompt = compact_prompt.as_ref().unwrap_or(prompt);
    let compat = model.compat.unwrap_or(provider.compat);
    let config = tau_provider_responses::AttemptConfig {
        standalone_tool_outputs: provider.standalone_tool_outputs,
        base_url: provider.base_url.clone(),
        api_key: provider.api_key.clone(),
        max_output_tokens: if matches!(route, Route::ChatGptPlan) {
            0
        } else {
            attempt_output_tokens(
                model.requested_output_tokens(provider.max_output_tokens),
                summary_config,
                compact_prompt.is_some(),
            )
        },
        transport: provider.transport,
        prompt_cache: compat.openai_prompt_cache.map(|cache| match cache.key {
            OpenAiPromptCacheKey::Agent => match cache.options {
                OpenAiPromptCacheOptions::Implicit { ttl } => {
                    tau_provider_responses::PromptCachePolicy {
                        mode: tau_provider_responses::PromptCacheMode::Implicit,
                        ttl: lower_prompt_cache_ttl(ttl),
                    }
                }
                OpenAiPromptCacheOptions::Explicit { ttl, boundary: _ } => {
                    tau_provider_responses::PromptCachePolicy {
                        mode: tau_provider_responses::PromptCacheMode::Explicit,
                        ttl: lower_prompt_cache_ttl(ttl),
                    }
                }
            },
        }),
    };
    let model = tau_provider_responses::AttemptModel {
        id: model.id.clone(),
    };
    let mut sampler = ResponsesResponseSampler::new();
    let mut backend_reached = false;
    let prepared = if let Some(grok) = grok {
        if !grok.function_tools && !effective_prompt.tools.is_empty() {
            return invalid_compaction(
                agent_prompt_id,
                prompt,
                provider,
                "Grok route has no configured function-tool capability",
                false,
                provider_attempt,
            );
        }
        // Only native wire lowering needs an ordinary-inference copy. The
        // shared transport still receives standalone operation metadata for
        // diagnostics and debug attribution.
        let mut native_prompt = effective_prompt.clone();
        if compact_prompt.is_some() {
            native_prompt.operation = tau_proto::PromptOperation::Inference;
            native_prompt.compaction = None;
        }
        match GrokRequest::lower(
            &native_prompt,
            &model,
            config.max_output_tokens,
            &grok.reasoning_efforts,
            grok.native_tool_images,
        ) {
            Ok(request) => Some(request),
            Err(_) => {
                return invalid_compaction(
                    agent_prompt_id,
                    prompt,
                    provider,
                    "Grok request uses unsupported capabilities",
                    false,
                    provider_attempt,
                );
            }
        }
    } else {
        None
    };
    let plan_prepared = if chatgpt_plan {
        match tau_provider_chatgpt::request::lower(effective_prompt, &model) {
            Ok(request) => Some(request),
            Err(_) => {
                return invalid_compaction(
                    agent_prompt_id,
                    prompt,
                    provider,
                    "ChatGPT plan request contains unsupported capabilities",
                    false,
                    provider_attempt,
                );
            }
        }
    } else {
        None
    };
    let outcome =
        forward_debug_capture_policy(debug_provider_requests, |debug_provider_requests| {
            let mut on_update = |update: tau_provider_responses::AttemptUpdate<'_>| match update {
                tau_provider_responses::AttemptUpdate::Dispatched(dispatched_at) => {
                    backend_reached = true;
                    sampler.mark_dispatched(dispatched_at);
                }
                tau_provider_responses::AttemptUpdate::Progress(progress) => {
                    sampler.emit_if_due(agent_prompt_id, prompt, progress, writer);
                }
            };
            #[cfg(test)]
            FORWARDED_DIAGNOSTIC_OPERATION.with(|observed| {
                observed.borrow_mut().push(effective_prompt.operation);
            });
            if let Some(request) = plan_prepared
                .as_ref()
                .or_else(|| prepared.as_ref().map(GrokRequest::prepared))
            {
                tau_provider_responses::run_prepared_sse_attempt_with_diagnostics(
                    effective_prompt,
                    &config,
                    &model,
                    request,
                    debug_provider_requests,
                    provider.cache_diagnostics,
                    Some(provider_attempt),
                    &mut on_update,
                    is_canceled,
                    network,
                )
            } else {
                tau_provider_responses::run_attempt_with_diagnostics(
                    effective_prompt,
                    &config,
                    &model,
                    debug_provider_requests,
                    provider.cache_diagnostics,
                    Some(provider_attempt),
                    &mut on_update,
                    is_canceled,
                    network,
                )
            }
        });
    match outcome {
        tau_provider_responses::AttemptOutcome::Completed(mut success) => {
            if let Some(config) = summary_config.filter(|_| compact_prompt.is_some()) {
                match success.stop_reason {
                    tau_proto::ProviderStopReason::EndTurn => {
                        success.output_items =
                            match validate_responses_narrative_output(success.output_items, config)
                            {
                                Ok(output) => vec![output],
                                Err(error) => {
                                    return PromptAttemptOutcome::Terminal {
                                        finished: Box::new(finished(
                                            agent_prompt_id,
                                            prompt,
                                            provider,
                                            Vec::new(),
                                            tau_proto::ProviderStopReason::Error,
                                            Some(error.to_string()),
                                            Some(error.failure_kind()),
                                            success.usage,
                                            success.provider_response_id,
                                            backend_reached,
                                            provider_attempt,
                                        )),
                                        progress: tau_provider_responses::AttemptProgress {
                                            accounting: Default::default(),
                                            output_items: Vec::new(),
                                            response_bytes_received: 0,
                                            has_timed_semantic_output: true,
                                        },
                                    };
                                }
                            };
                    }
                    tau_proto::ProviderStopReason::Length => {
                        // Preserve the incomplete terminal unchanged. The
                        // harness records it outside
                        // context and closes the transaction.
                    }
                    _ => {
                        return invalid_compaction(
                            agent_prompt_id,
                            prompt,
                            provider,
                            "summary compactor did not complete its output",
                            backend_reached,
                            provider_attempt,
                        );
                    }
                }
            }
            sampler.flush_from(agent_prompt_id, prompt, &success, writer);
            PromptAttemptOutcome::Finished(Box::new(finished(
                agent_prompt_id,
                prompt,
                provider,
                success.output_items,
                success.stop_reason,
                None,
                None,
                success.usage,
                success.provider_response_id,
                backend_reached,
                provider_attempt,
            )))
        }
        tau_provider_responses::AttemptOutcome::Retryable {
            decision,
            mut progress,
            canonical_unauthorized,
        } => {
            if chatgpt_plan && compact_prompt.is_none() {
                return invalid_compaction(
                    agent_prompt_id,
                    prompt,
                    provider,
                    &format!(
                        "ChatGPT plan request stopped: {}. Check account permission and ChatGPT Settings > Usage; no billing fallback or automatic retry was used.",
                        decision.class.public_reason()
                    ),
                    backend_reached,
                    provider_attempt,
                );
            }
            if summary_retry_is_terminal(compact_prompt.is_some(), &progress) {
                if decision.class == crate::RetryClass::IncompleteThinking {
                    let mut terminal = finished(
                        agent_prompt_id,
                        prompt,
                        provider,
                        Vec::new(),
                        tau_proto::ProviderStopReason::Error,
                        None,
                        Some(tau_proto::ProviderFailureKind::Unknown),
                        progress.accounting.usage.take(),
                        progress.accounting.provider_response_id.take(),
                        backend_reached,
                        provider_attempt,
                    );
                    crate::retry_status::describe_summary_failure(&mut terminal, decision.class);
                    progress.output_items.clear();
                    return PromptAttemptOutcome::Terminal {
                        finished: Box::new(terminal),
                        progress,
                    };
                }
                return invalid_compaction(
                    agent_prompt_id,
                    prompt,
                    provider,
                    "summary compactor failed after semantic output",
                    backend_reached,
                    provider_attempt,
                );
            }
            PromptAttemptOutcome::Retry {
                decision,
                progress,
                backend_reached,
                canonical_unauthorized,
            }
        }
        tau_provider_responses::AttemptOutcome::Canceled { progress } => {
            PromptAttemptOutcome::Canceled {
                progress,
                backend_reached,
            }
        }
        tau_provider_responses::AttemptOutcome::Terminal(mut failure) => {
            // The summary is private; an empty public terminal must not turn
            // accepted semantic output into pre-output recovery authority.
            if compact_prompt.is_some()
                && failure.progress.has_timed_semantic_output
                && failure.failure_kind
                    == Some(tau_proto::ProviderFailureKind::ContextWindowExceeded)
            {
                failure.failure_kind = Some(tau_proto::ProviderFailureKind::Unknown);
            }
            if chatgpt_plan
                && failure.stop_reason != tau_proto::ProviderStopReason::RepetitionDetected
            {
                failure.stop_reason = tau_proto::ProviderStopReason::Error;
            }
            terminal_failure(
                agent_prompt_id,
                prompt,
                provider,
                failure,
                backend_reached,
                provider_attempt,
            )
        }
    }
}

/// Dispatch one native compact attempt; never repeat ambiguous paid work as a
/// local summary and never expose unvalidated output to the harness.
#[allow(clippy::too_many_arguments)]
fn run_grok_compact(
    agent_prompt_id: &tau_proto::AgentPromptId,
    prompt: &tau_proto::AgentPromptCreated,
    provider: &ResponsesProvider,
    model: &ResponsesModel,
    grok: &crate::GrokModel,
    debug_provider_requests: bool,
    is_canceled: &mut impl FnMut() -> bool,
    network: &tau_provider::OutboundNetworkPolicy,
    provider_attempt: tau_proto::ProviderAttempt,
) -> PromptAttemptOutcome {
    if !grok.function_tools && !prompt.tools.is_empty() {
        return invalid_compaction(
            agent_prompt_id,
            prompt,
            provider,
            "Grok route has no configured function-tool capability",
            false,
            provider_attempt,
        );
    }
    let model = tau_provider_responses::AttemptModel {
        id: model.id.clone(),
    };
    let body = match GrokRequest::lower_compact(
        prompt,
        &model,
        &grok.reasoning_efforts,
        grok.native_tool_images,
    ) {
        Ok(body) => body,
        Err(_) => {
            return invalid_compaction(
                agent_prompt_id,
                prompt,
                provider,
                "Grok compact request uses unsupported capabilities",
                false,
                provider_attempt,
            );
        }
    };
    let diagnostics = tau_provider_responses::CompactDiagnostics::new(
        prompt,
        model.clone(),
        provider.base_url.clone(),
        provider.api_key.clone(),
        debug_provider_requests,
        provider.cache_diagnostics,
        provider_attempt,
    );
    match tau_provider_grok::compact::run(
        &body,
        &provider.base_url,
        &provider.api_key,
        network,
        is_canceled,
        &diagnostics,
    ) {
        GrokCompactOutcome::Completed(success) => {
            PromptAttemptOutcome::Finished(Box::new(finished(
                agent_prompt_id,
                prompt,
                provider,
                vec![success.output],
                tau_proto::ProviderStopReason::EndTurn,
                None,
                None,
                success.usage,
                success.response_id,
                true,
                provider_attempt,
            )))
        }
        GrokCompactOutcome::Canceled {
            dispatched,
            accounting,
        } => PromptAttemptOutcome::Canceled {
            progress: tau_provider_responses::AttemptProgress {
                accounting,
                output_items: Vec::new(),
                response_bytes_received: 0,
                has_timed_semantic_output: false,
            },
            backend_reached: dispatched,
        },
        GrokCompactOutcome::Retryable {
            decision,
            dispatched,
        } => PromptAttemptOutcome::Retry {
            decision,
            progress: tau_provider_responses::AttemptProgress {
                accounting: Default::default(),
                output_items: Vec::new(),
                response_bytes_received: 0,
                has_timed_semantic_output: false,
            },
            backend_reached: dispatched,
            canonical_unauthorized: false,
        },
        GrokCompactOutcome::Failed {
            dispatched,
            accounting,
        } => rejected_compaction(
            agent_prompt_id,
            prompt,
            provider,
            "Grok native compaction failed; no replacement was installed",
            dispatched,
            provider_attempt,
            *accounting,
        ),
    }
}

/// Preserve an adapter's validated partial failure without granting retry,
/// output-length continuation or context-overflow recovery authority.
fn terminal_failure(
    agent_prompt_id: &tau_proto::AgentPromptId,
    prompt: &tau_proto::AgentPromptCreated,
    provider: &ResponsesProvider,
    mut failure: tau_provider_responses::AttemptFailure,
    backend_reached: bool,
    provider_attempt: tau_proto::ProviderAttempt,
) -> PromptAttemptOutcome {
    // Failure reports are observable before the harness classifies standalone
    // compaction. Keep private summary prose out of that report; successful
    // Length outcomes retain their separate, approved accounting path.
    if prompt.operation == tau_proto::PromptOperation::StandaloneCompaction {
        failure.output_items.clear();
    }
    PromptAttemptOutcome::Terminal {
        finished: Box::new(finished(
            agent_prompt_id,
            prompt,
            provider,
            failure.output_items,
            failure.stop_reason,
            Some(failure.message),
            failure.failure_kind,
            failure.usage,
            failure.provider_response_id,
            backend_reached,
            provider_attempt,
        )),
        progress: failure.progress,
    }
}

/// Convert a validated public cache lifetime into the Responses adapter type.
fn lower_prompt_cache_ttl(ttl: OpenAiPromptCacheTtl) -> tau_provider_responses::PromptCacheTtl {
    match ttl {
        OpenAiPromptCacheTtl::Minutes30 => tau_provider_responses::PromptCacheTtl::Minutes30,
    }
}

fn summary_retry_is_terminal(
    is_compaction: bool,
    progress: &tau_provider_responses::AttemptProgress,
) -> bool {
    is_compaction && progress.has_timed_semantic_output
}

fn attempt_output_tokens(
    ordinary: u32,
    summary: Option<SummaryCompactionConfig>,
    is_compaction: bool,
) -> u32 {
    summary
        .filter(|_| is_compaction)
        .and_then(SummaryCompactionConfig::max_output_tokens)
        .unwrap_or(ordinary)
}

fn materialize_summary_prompt(
    prompt: &tau_proto::AgentPromptCreated,
) -> Result<tau_proto::AgentPromptCreated, &'static str> {
    let mut compact = prompt.clone();
    tau_provider::local_summary_compaction::replace_trailing_trigger_at(
        &mut compact.context,
        compact.summary_time.unwrap_or_default(),
    )?;
    Ok(compact)
}

fn resolved_summary_config(model: &ResponsesModel) -> Option<SummaryCompactionConfig> {
    let config = match model.local_summary_compaction {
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

fn validate_responses_narrative_output(
    mut items: Vec<tau_proto::ContextItem>,
    config: SummaryCompactionConfig,
) -> Result<
    tau_proto::ContextItem,
    crate::local_summary_validation_error::LocalSummaryValidationError,
> {
    // Full reasoning is already present as ReasoningText. Only summary_text
    // needs to be counted here, before discarding the opaque replay item.
    let mut summary_bytes = 0_u64;
    for item in &items {
        if let tau_proto::ContextItem::Reasoning(item) = item {
            for part in tau_proto::cbor_array_field(item.value(), "summary")
                .into_iter()
                .flatten()
            {
                if tau_proto::cbor_field(part, "type").and_then(tau_proto::CborValue::as_text)
                    == Some("summary_text")
                {
                    let text = tau_proto::cbor_field(part, "text")
                        .and_then(tau_proto::CborValue::as_text)
                        .ok_or_else(|| "summary compactor returned invalid reasoning".to_owned())?;
                    summary_bytes =
                        summary_bytes.saturating_add(u64::try_from(text.len()).unwrap_or(u64::MAX));
                }
            }
        }
    }
    items.retain(|item| !matches!(item, tau_proto::ContextItem::Reasoning(_)));
    super::chat_completions::validate_resolved_narrative_output(items, config, summary_bytes)
}

fn invalid_compaction(
    agent_prompt_id: &tau_proto::AgentPromptId,
    prompt: &tau_proto::AgentPromptCreated,
    provider: &ResponsesProvider,
    message: &str,
    backend_reached: bool,
    provider_attempt: tau_proto::ProviderAttempt,
) -> PromptAttemptOutcome {
    rejected_compaction(
        agent_prompt_id,
        prompt,
        provider,
        message,
        backend_reached,
        provider_attempt,
        Default::default(),
    )
}

/// Rejection discards the replacement, not the response-local accounting.
fn rejected_compaction(
    agent_prompt_id: &tau_proto::AgentPromptId,
    prompt: &tau_proto::AgentPromptCreated,
    provider: &ResponsesProvider,
    message: &str,
    backend_reached: bool,
    provider_attempt: tau_proto::ProviderAttempt,
    accounting: tau_provider_responses::ResponseAccounting,
) -> PromptAttemptOutcome {
    PromptAttemptOutcome::Terminal {
        finished: Box::new(finished(
            agent_prompt_id,
            prompt,
            provider,
            Vec::new(),
            tau_proto::ProviderStopReason::Error,
            Some(message.to_owned()),
            Some(tau_proto::ProviderFailureKind::RequestRejected),
            accounting.usage,
            accounting.provider_response_id,
            backend_reached,
            provider_attempt,
        )),
        progress: tau_provider_responses::AttemptProgress {
            accounting: Default::default(),
            output_items: Vec::new(),
            response_bytes_received: 0,
            has_timed_semantic_output: false,
        },
    }
}

/// Forward the durable-session capture decision unchanged across the extension
/// boundary into the generic Responses adapter.
fn forward_debug_capture_policy<T>(
    debug_provider_requests: bool,
    run: impl FnOnce(bool) -> T,
) -> T {
    #[cfg(test)]
    FORWARDED_DEBUG_CAPTURE_POLICY.with(|observed| {
        observed.borrow_mut().push(debug_provider_requests);
    });
    run(debug_provider_requests)
}

/// Drain policy values observed at the real adapter invocation seam.
#[cfg(test)]
fn take_forwarded_debug_capture_policy() -> Vec<bool> {
    FORWARDED_DEBUG_CAPTURE_POLICY.with(|observed| std::mem::take(&mut *observed.borrow_mut()))
}

/// Extension-owned outcome for the generic Responses finite attempt.
pub enum PromptAttemptOutcome {
    /// Completion produced a terminal provider response.
    Finished(Box<tau_proto::ProviderResponseFinishedReport>),
    /// Scheduler may retry from the full local transcript.
    Retry {
        /// Exact HTTP unauthorized fact, consumed only by native OAuth routing.
        canonical_unauthorized: bool,
        decision: tau_provider::retry_policy::RetryDecision,
        progress: tau_provider_responses::AttemptProgress,
        /// Whether this attempt crossed the backend dispatch boundary.
        backend_reached: bool,
    },
    /// Cancellation won the finite attempt.
    Canceled {
        progress: tau_provider_responses::AttemptProgress,
        /// Whether this attempt crossed the backend dispatch boundary.
        backend_reached: bool,
    },
    /// A permanent failure ended the prompt.
    Terminal {
        finished: Box<tau_proto::ProviderResponseFinishedReport>,
        progress: tau_provider_responses::AttemptProgress,
    },
}

#[allow(clippy::too_many_arguments)]
fn finished(
    agent_prompt_id: &tau_proto::AgentPromptId,
    prompt: &tau_proto::AgentPromptCreated,
    provider: &ResponsesProvider,
    output_items: Vec<tau_proto::ContextItem>,
    stop_reason: tau_proto::ProviderStopReason,
    error: Option<String>,
    failure_kind: Option<tau_proto::ProviderFailureKind>,
    usage: Option<tau_proto::ProviderTokenUsage>,
    provider_response_id: Option<String>,
    backend_reached: bool,
    provider_attempt: tau_proto::ProviderAttempt,
) -> tau_proto::ProviderResponseFinishedReport {
    tau_proto::ProviderResponseFinishedReport {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,
        agent_prompt_id: agent_prompt_id.clone(),
        agent_id: prompt.agent_id.clone(),
        output_items,
        stop_reason,
        error,
        failure_kind,
        context_limit_telemetry: None,
        recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        originator: prompt.originator.clone(),
        usage,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: backend_reached.then_some(tau_proto::ProviderBackend {
            kind: tau_proto::ProviderBackendKind::PublicResponses,
            base_url: provider.base_url.clone(),
            transport: backend_transport(provider),
            stale_chain_fallback: false,
        }),
        provider_response_id,
        ws_pool_delta: None,
        provider_attempt,
    }
}

fn backend_transport(provider: &ResponsesProvider) -> tau_proto::ProviderBackendTransport {
    match provider.transport {
        tau_provider_responses::Transport::Sse => tau_proto::ProviderBackendTransport::HttpSse,
        tau_provider_responses::Transport::Websocket => {
            tau_proto::ProviderBackendTransport::Websocket
        }
    }
}
