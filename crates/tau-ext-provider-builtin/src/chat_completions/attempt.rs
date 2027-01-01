//! Extension policy adapter for one finite Chat Completions attempt.

use std::borrow::Cow;

use tau_provider::local_summary_compaction::Config as SummaryCompactionConfig;

use super::sampling::ResponseSampler;
use super::{
    ChatCompletionsCompat, ChatCompletionsModel, ChatCompletionsProvider,
    ChatCompletionsReasoningEffort, ChatCompletionsReasoningEffortWire,
};
use crate::local_summary_validation_error::LocalSummaryValidationError;
use crate::report_sink::ProviderReportSink;

/// The official GPT-6.1/6.2 Chat Completions surface is text-only for tool
/// traffic; compatible proxies retain their separately configured contract.
pub(crate) fn is_toolless_openai_route(
    provider: &ChatCompletionsProvider,
    model: &ChatCompletionsModel,
) -> bool {
    matches!(
        model.id.as_str(),
        "gpt-6.1-sol" | "gpt-6.1-terra" | "gpt-6.2-astra" | "gpt-6.2-sol"
    ) && provider.base_url.trim_end_matches('/') == "https://api.openai.com/v1"
}

/// Reject unsupported tool traffic instead of silently dropping conversation
/// history when switching a coding session to the public text-only route.
fn has_tool_traffic(prompt: &tau_proto::AgentPromptCreated) -> bool {
    let is_tool_item = |item: &tau_proto::ContextItem| {
        matches!(
            item,
            tau_proto::ContextItem::ToolCall(_) | tau_proto::ContextItem::ToolResult(_)
        )
    };
    !prompt.tools.is_empty()
        || !prompt.hosted_tools.is_empty()
        || prompt.context.blocks.iter().any(|block| match block {
            tau_proto::ContextBlock::UserInput(block) => block.items.iter().any(is_tool_item),
            tau_proto::ContextBlock::AssistantResponse(block) => {
                block.output_items.iter().any(is_tool_item)
            }
            tau_proto::ContextBlock::ToolResults(block) => !block.items.is_empty(),
        })
}

/// Resolve the same compatibility policy for publication and request lowering.
pub(crate) fn resolved_compat<'a>(
    provider: &'a ChatCompletionsProvider,
    model: &'a ChatCompletionsModel,
) -> Cow<'a, ChatCompletionsCompat> {
    if let Some(compat) = &model.compat {
        return Cow::Borrowed(compat);
    }
    let inherited = &provider.compat;
    let has_three_effort_bands =
        model.id.as_str() == "muse-glimmer-1.5" || is_qwen4_35b_a3b(&model.id);
    if !has_three_effort_bands || !uses_generic_reasoning_effort(inherited) {
        return Cow::Borrowed(inherited);
    }

    use tau_proto::NativeReasoningEffort::{High, Low, XHigh};

    // Qwen4 rejects `medium`, and native Renference Glimmer 1.5 treats it
    // as an alias for `high`. Use three distinct levels for both routes.
    Cow::Owned(ChatCompletionsCompat {
        reasoning_effort: Some(ChatCompletionsReasoningEffort {
            mapping: [(0, Low), (350_000, High), (800_000, XHigh)]
                .map(|(cut, level)| tau_proto::ReasoningEffortBand {
                    from: tau_proto::ReasoningIntensity::from_millionths(cut),
                    level,
                })
                .into(),
            wire: ChatCompletionsReasoningEffortWire::Literal,
        }),
        ..inherited.clone()
    })
}

/// Match the local alias and its hyphenated variants, not neighboring models.
fn is_qwen4_35b_a3b(id: &tau_proto::ModelName) -> bool {
    let Some(suffix) = id.as_str().strip_prefix("qwen4:35b-a3b") else {
        return false;
    };
    suffix.is_empty()
        || suffix
            .strip_prefix('-')
            .is_some_and(|variant| !variant.is_empty() && !variant.contains('/'))
}

/// Keep custom provider effort policies; specialize only generic defaults.
fn uses_generic_reasoning_effort(compat: &ChatCompletionsCompat) -> bool {
    use tau_proto::NativeReasoningEffort::{High, Low, Medium, Minimal};

    let Some(effort) = &compat.reasoning_effort else {
        return true;
    };
    effort.wire == ChatCompletionsReasoningEffortWire::OpenAi
        && (compat.reasoning_effort == ChatCompletionsCompat::openai_defaults().reasoning_effort
            // Some compatible endpoints publish the usual OpenAI levels but
            // don't offer `none`.
            || effort.mapping
                == crate::ReasoningEffortMapping::standard([Minimal, Low, Medium, High]).mapping)
}

/// Resolve profile controls while omitting unsupported tool selectors on the
/// official tool-less route, including `None` used by local-summary
/// compaction.
fn model_compat(
    provider: &ChatCompletionsProvider,
    model: &ChatCompletionsModel,
) -> tau_provider_chat_completions::AttemptCompat {
    let mut compat = lower_compat(&resolved_compat(provider, model));
    if is_toolless_openai_route(provider, model) {
        compat.tool_choice = false;
        compat.parallel_tool_calls = false;
    }
    compat
}

/// Return publication records for one extension-owned compatible profile.
pub fn models_for_provider(
    provider_name: &tau_proto::ProviderName,
    provider: &ChatCompletionsProvider,
) -> Vec<tau_proto::ProviderModelInfo> {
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
            let compat = resolved_compat(provider, model);
            let builtin = super::builtin_estimated_prices(&model.id);
            let builtin_uncached = builtin.map(|prices| prices.0);
            let builtin_cached = builtin.map(|prices| prices.1);
            let builtin_output = builtin.map(|prices| prices.2);
            // These models support tools on Responses, not public Chat
            // Completions. Do not impose OpenAI's endpoint contract
            // on third-party proxies.
            let tools_supported = !is_toolless_openai_route(provider, model);
            let background_images = tau_proto::ModelTag::new(tau_proto::BACKGROUND_IMAGES_TAG);
            tags.retain(|tag| {
                tag != &background_images
                    && tag.as_str() != tau_proto::AUDIO_RESULTS_TAG
                    && tag.as_str() != tau_proto::SCHEME_EXEC_GRAMMAR_TAG
            });
            if model.supports_image_tool_results(provider) {
                tags.push(background_images);
            }
            if tools_supported
                && !model.supported_tool_types.is_empty()
                && compat.scheme_exec_grammar
            {
                tags.push(tau_proto::ModelTag::new(tau_proto::SCHEME_EXEC_GRAMMAR_TAG));
            }
            tau_proto::ProviderModelInfo {
                id: tau_proto::ModelId::new(provider_name.clone(), model.id.clone()),
                display_name: model.display_name.clone(),
                tags,
                hosted_tool_capabilities: Vec::new(),
                supported_tool_types: if tools_supported {
                    model.supported_tool_types.clone()
                } else {
                    Vec::new()
                },
                input_modalities: model.input_modalities.clone(),
                tool_result_modalities: model.tool_result_modalities.clone(),
                supports_parallel_tool_calls: tools_supported
                    && model.supports_parallel_tool_calls
                    && model
                        .supported_tool_types
                        .contains(&tau_proto::ToolType::Function),
                default_affinity: 0,
                context_window: model.context_window,
                max_input_tokens: model.max_input_tokens,
                max_output_tokens: model
                    .max_output_tokens
                    .map(|tokens| tau_proto::TokenCount::new(u64::from(tokens.get()))),
                efforts: compat.reasoning_effort.as_ref().map_or_else(
                    tau_proto::ReasoningEffortCapability::default,
                    |config| {
                        if config.wire == super::ChatCompletionsReasoningEffortWire::Omit {
                            let level = config.mapping[0].level;
                            tau_proto::ReasoningEffortCapability {
                                control: tau_proto::ReasoningEffortControl::Fixed { level },
                                provider_default: Some(level),
                            }
                        } else {
                            tau_proto::ReasoningEffortCapability {
                                control: tau_proto::ReasoningEffortControl::Mapped {
                                    mapping: config.mapping.clone(),
                                },
                                provider_default: None,
                            }
                        }
                    },
                ),
                verbosities: vec![tau_proto::Verbosity::Medium],
                thinking_summaries: vec![tau_proto::ThinkingSummary::Off],
                supports_compaction: false,
                supports_standalone_compaction: super::resolved_local_summary_compaction(
                    model.local_summary_compaction,
                    model,
                )
                .is_some(),
                standalone_compaction_generation_negative: false,
                standalone_compaction_threshold: None,
                cache_policy: model.cache_contract.map(|contract| {
                    contract
                        .runtime_policy()
                        .expect("deserialized cache contract remains valid")
                }),
                est_uncached_input_cost_1m_usd: model
                    .est_uncached_input_cost_1m_usd
                    .or(builtin_uncached),
                est_cached_input_cost_1m_usd: model.est_cached_input_cost_1m_usd.or(builtin_cached),
                est_cache_write_input_cost_1m_usd: model.est_cache_write_input_cost_1m_usd,
                est_output_cost_1m_usd: model.est_output_cost_1m_usd.or(builtin_output),
                est_cache_storage_cost_1m_token_hour_usd: model
                    .est_cache_storage_cost_1m_token_hour_usd,
            }
        })
        .collect()
}

/// Run one finite backend attempt while owning all public event
/// sampling/writes.
#[allow(clippy::too_many_arguments)] // Boundary inputs are intentionally explicit and have distinct owners.
pub fn run_prompt_attempt<S: ProviderReportSink>(
    agent_prompt_id: &tau_proto::AgentPromptId,
    prompt: &tau_proto::AgentPromptCreated,
    provider: &ChatCompletionsProvider,
    model: &ChatCompletionsModel,
    debug_provider_requests: bool,
    writer: &mut S,
    is_canceled: &mut impl FnMut() -> bool,
    network: &tau_provider::OutboundNetworkPolicy,
    provider_attempt: tau_proto::ProviderAttempt,
) -> PromptAttemptOutcome {
    if is_toolless_openai_route(provider, model) && has_tool_traffic(prompt) {
        return PromptAttemptOutcome::Terminal {
            finished: Box::new(finished(
                agent_prompt_id,
                prompt,
                &provider.base_url,
                Vec::new(),
                tau_proto::ProviderStopReason::Error,
                Some("This model's tool traffic requires a Responses profile, not public Chat Completions".to_owned()),
                Some(tau_proto::ProviderFailureKind::RequestRejected),
                None,
                false,
                provider_attempt,
            )),
            progress: tau_provider_chat_completions::SemanticProgress::None,
        };
    }
    let mut extra_body = provider.extra_body.clone();
    let mut policy_cap = provider.max_output_tokens;
    // A summary must choose the images that ordinary inference would retain
    // before appending its instruction. Keep inference-only overrides off its
    // wire.
    let sizing_summary = !prompt.operation.is_inference() && model.image_limits.is_some();
    if prompt.operation.is_inference() || sizing_summary {
        extra_body.extend(model.extra_body.clone());
        if let Some(tier) = prompt
            .model_params
            .effort
            .effective
            .selector()
            .and_then(|selector| model.effort_overrides.get(&selector))
        {
            extra_body.extend(tier.extra_body.clone());
            if let Some(cap) = tier.max_output_tokens {
                policy_cap = policy_cap.min(cap.get());
            }
        }
    }
    let ordinary_image_policy = sizing_summary.then(|| {
        let max_output_tokens = model.requested_output_tokens(policy_cap);
        policy_cap = provider.max_output_tokens;
        tau_provider_chat_completions::OrdinaryImagePolicy {
            max_output_tokens,
            extra_body: std::mem::replace(&mut extra_body, provider.extra_body.clone()),
        }
    });
    let config = tau_provider_chat_completions::AttemptConfig {
        ordinary_image_policy,
        application_idle_timeout_secs: provider.application_idle_timeout_secs,
        base_url: provider.base_url.clone(),
        unix_socket: provider.unix_socket.clone(),
        api_key: provider.api_key.clone(),
        max_output_tokens: model.requested_output_tokens(policy_cap),
        local_summary_compaction: super::resolved_local_summary_compaction(
            model.local_summary_compaction,
            model,
        ),
        extra_body,
        compat: model_compat(provider, model),
    };
    let wire_model = tau_provider_chat_completions::AttemptModel {
        id: model.id.clone(),
        supports_image_tool_results: model.supports_image_tool_results(provider),
        image_limits: model.image_limits,
    };
    let mut sampler = ResponseSampler::new();
    let outcome = tau_provider_chat_completions::run_attempt_with_diagnostics(
        provider_attempt,
        prompt,
        &config,
        &wire_model,
        debug_provider_requests,
        provider.cache_diagnostics,
        &mut |update| match update {
            tau_provider_chat_completions::AttemptUpdate::Dispatched(at) => {
                sampler.mark_dispatched(at);
            }
            tau_provider_chat_completions::AttemptUpdate::Progress(progress) => {
                sampler.emit_if_due(agent_prompt_id, prompt, progress, writer);
            }
        },
        is_canceled,
        network,
    );
    match outcome {
        tau_provider_chat_completions::AttemptOutcome::Completed(mut success) => {
            if prompt.operation == tau_proto::PromptOperation::StandaloneCompaction {
                if !matches!(
                    success.stop_reason,
                    tau_proto::ProviderStopReason::EndTurn | tau_proto::ProviderStopReason::Length
                ) {
                    return PromptAttemptOutcome::Terminal {
                        finished: Box::new(finished(
                            agent_prompt_id,
                            prompt,
                            &provider.base_url,
                            Vec::new(),
                            tau_proto::ProviderStopReason::Error,
                            Some("summary compactor did not complete its output".to_owned()),
                            Some(tau_proto::ProviderFailureKind::RequestRejected),
                            success.usage,
                            success.facts.backend_reached,
                            success.facts.provider_attempt,
                        )),
                        progress: tau_provider_chat_completions::SemanticProgress::Parsed,
                    };
                }
                match validate_local_summary_terminal(
                    &success.output_items,
                    &prompt.local_summary_continuation,
                    success.stop_reason,
                    super::resolved_local_summary_compaction(model.local_summary_compaction, model)
                        .expect("standalone compaction is dispatched only for a supported model"),
                ) {
                    Ok(output) => success.output_items = output,
                    Err(error) => {
                        return PromptAttemptOutcome::Terminal {
                            finished: Box::new(finished(
                                agent_prompt_id,
                                prompt,
                                &provider.base_url,
                                Vec::new(),
                                tau_proto::ProviderStopReason::Error,
                                Some(error.to_string()),
                                Some(error.failure_kind()),
                                success.usage,
                                success.facts.backend_reached,
                                success.facts.provider_attempt,
                            )),
                            progress: tau_provider_chat_completions::SemanticProgress::Parsed,
                        };
                    }
                }
            }
            // A partial tool without a name cannot become a ToolCall item.
            // Keep its length terminal and usage, but don't authorize reasoning
            // replay.
            let error = (prompt.operation.is_inference() && success.length_cut_off_unnamed_tool)
                .then(|| "Model reached its output-token limit while producing a tool call. The incomplete call was not executed.".to_owned());
            sampler.flush_from(agent_prompt_id, prompt, &success, writer);
            PromptAttemptOutcome::Finished(Box::new(finished(
                agent_prompt_id,
                prompt,
                &provider.base_url,
                success.output_items,
                success.stop_reason,
                error,
                None,
                success.usage,
                success.facts.backend_reached,
                success.facts.provider_attempt,
            )))
        }
        tau_provider_chat_completions::AttemptOutcome::Retryable {
            accounting,
            progress,
            facts,
            decision,
            ..
        } if prompt.operation == tau_proto::PromptOperation::StandaloneCompaction
            && progress == tau_provider_chat_completions::SemanticProgress::Parsed =>
        {
            let mut terminal = finished(
                agent_prompt_id,
                prompt,
                &provider.base_url,
                Vec::new(),
                tau_proto::ProviderStopReason::Error,
                Some("summary compactor failed after semantic output".to_owned()),
                Some(tau_proto::ProviderFailureKind::Unknown),
                accounting.usage,
                facts.backend_reached,
                facts.provider_attempt,
            );
            crate::retry_status::describe_summary_failure(&mut terminal, decision.class);
            PromptAttemptOutcome::Terminal {
                finished: Box::new(terminal),
                progress,
            }
        }
        tau_provider_chat_completions::AttemptOutcome::Retryable {
            decision,
            live_detail,
            progress,
            facts,
            accounting,
        } => PromptAttemptOutcome::Retry {
            live_detail,
            accounting,
            decision,
            progress,
            backend_reached: facts.backend_reached,
        },
        tau_provider_chat_completions::AttemptOutcome::Canceled { progress, facts } => {
            PromptAttemptOutcome::Canceled { progress, facts }
        }
        tau_provider_chat_completions::AttemptOutcome::Terminal(mut failure) => {
            // Private compact output is omitted from the terminal. Do not let
            // that empty shape restore pre-output capacity-retreat authority.
            if prompt.operation == tau_proto::PromptOperation::StandaloneCompaction
                && failure.progress == tau_provider_chat_completions::SemanticProgress::Parsed
                && failure.failure_kind
                    == Some(tau_proto::ProviderFailureKind::ContextWindowExceeded)
            {
                failure.failure_kind = Some(tau_proto::ProviderFailureKind::Unknown);
            }
            PromptAttemptOutcome::Terminal {
                finished: Box::new(finished(
                    agent_prompt_id,
                    prompt,
                    &provider.base_url,
                    Vec::new(),
                    failure.stop_reason,
                    Some(failure.message),
                    failure.failure_kind,
                    failure.accounting.usage,
                    failure.facts.backend_reached,
                    failure.facts.provider_attempt,
                )),
                progress: failure.progress,
            }
        }
    }
}

/// Keep length fragments provisional and assemble exact narrative bytes only
/// after a successful terminal; both accumulated channels retain byte bounds.
fn validate_local_summary_terminal(
    items: &[tau_proto::ContextItem],
    continuation: &[tau_proto::LocalSummaryContinuationStep],
    stop: tau_proto::ProviderStopReason,
    config: SummaryCompactionConfig,
) -> Result<Vec<tau_proto::ContextItem>, LocalSummaryValidationError> {
    if continuation.is_empty() && stop == tau_proto::ProviderStopReason::EndTurn {
        return validate_resolved_narrative_output(items.to_vec(), config, 0)
            .map(|item| vec![item]);
    }
    let mut narrative = String::new();
    let mut reasoning_bytes = 0_u64;
    for prior in continuation
        .iter()
        .map(|step| step.response.output_items.as_slice())
        .chain(std::iter::once(items))
    {
        let (text, reasoning) =
            tau_proto::local_summary_output_parts(prior).map_err(str::to_owned)?;
        reasoning_bytes = reasoning_bytes
            .checked_add(reasoning as u64)
            .ok_or_else(|| "summary reasoning exceeds its byte limit".to_owned())?;
        if reasoning_bytes > config.max_output_bytes()
            || narrative.len() as u64 + text.len() as u64 > config.max_output_bytes()
        {
            return Err(
                "summary narrative or retained reasoning exceeds its byte limit"
                    .to_owned()
                    .into(),
            );
        }
        narrative.push_str(&text);
    }
    if stop == tau_proto::ProviderStopReason::Length {
        return Ok(items.to_vec());
    }
    if narrative.trim().is_empty() {
        return Err(LocalSummaryValidationError::EmptyNarrative);
    }
    Ok(vec![tau_proto::ContextItem::LocalCompactionNarrative(
        tau_proto::LocalCompactionNarrativeItem { narrative },
    )])
}

/// Lower serialized route capabilities into one backend attempt.
fn lower_compat(
    compat: &super::ChatCompletionsCompat,
) -> tau_provider_chat_completions::AttemptCompat {
    tau_provider_chat_completions::AttemptCompat {
        json_schema: compat.json_schema,
        scheme_exec_grammar: compat.scheme_exec_grammar,
        stream_options: compat.stream_options,
        parallel_tool_calls: compat.parallel_tool_calls,
        tool_choice: compat.tool_choice,
        prompt_cache: compat.openai_prompt_cache.map(|cache| match cache.key {
            crate::OpenAiPromptCacheKey::Agent => match cache.options {
                super::OpenAiPromptCacheOptions::Implicit { ttl } => {
                    tau_provider_chat_completions::PromptCache {
                        mode: tau_provider_chat_completions::PromptCacheMode::Implicit,
                        ttl: lower_prompt_cache_ttl(ttl),
                    }
                }
                super::OpenAiPromptCacheOptions::Explicit { ttl, boundary: _ } => {
                    tau_provider_chat_completions::PromptCache {
                        mode: tau_provider_chat_completions::PromptCacheMode::Explicit,
                        ttl: lower_prompt_cache_ttl(ttl),
                    }
                }
            },
        }),
        reasoning_effort: compat
            .reasoning_effort
            .as_ref()
            .and_then(|config| match config.wire {
                super::ChatCompletionsReasoningEffortWire::OpenAi => {
                    Some(tau_provider_chat_completions::ReasoningEffortWire::OpenAi)
                }
                super::ChatCompletionsReasoningEffortWire::Literal => {
                    Some(tau_provider_chat_completions::ReasoningEffortWire::Literal)
                }
                super::ChatCompletionsReasoningEffortWire::Omit => None,
            }),
        reasoning_replay: match compat.reasoning_replay {
            super::ChatCompletionsReasoningReplay::ReasoningContent => {
                tau_provider_chat_completions::ReasoningReplay::ReasoningContent
            }
            super::ChatCompletionsReasoningReplay::Reasoning => {
                tau_provider_chat_completions::ReasoningReplay::Reasoning
            }
            super::ChatCompletionsReasoningReplay::Both => {
                tau_provider_chat_completions::ReasoningReplay::Both
            }
        },
        single_initial_system_message: compat.single_initial_system_message,
        max_completion_tokens: compat.max_completion_tokens,
        cache_usage: match compat.cache_usage {
            super::CacheUsageCompat::None => tau_provider_chat_completions::CacheUsageCompat::None,
            super::CacheUsageCompat::OpenAi => {
                tau_provider_chat_completions::CacheUsageCompat::OpenAi
            }
            super::CacheUsageCompat::DeepSeek => {
                tau_provider_chat_completions::CacheUsageCompat::DeepSeek
            }
        },
    }
}

/// Convert a validated public cache lifetime into the Chat Completions adapter
/// type.
fn lower_prompt_cache_ttl(
    ttl: super::OpenAiPromptCacheTtl,
) -> tau_provider_chat_completions::PromptCacheTtl {
    match ttl {
        super::OpenAiPromptCacheTtl::Minutes30 => {
            tau_provider_chat_completions::PromptCacheTtl::Minutes30
        }
    }
}

/// Validate a completed local summary, including any reasoning counted by the
/// caller outside the projected items.
pub(crate) fn validate_resolved_narrative_output(
    items: Vec<tau_proto::ContextItem>,
    config: SummaryCompactionConfig,
    mut reasoning_bytes: u64,
) -> Result<tau_proto::ContextItem, LocalSummaryValidationError> {
    let mut message = None;
    for item in &items {
        match item {
            tau_proto::ContextItem::Message(item) if message.is_none() => message = Some(item),
            tau_proto::ContextItem::ReasoningText(item) => {
                reasoning_bytes = reasoning_bytes
                    .saturating_add(u64::try_from(item.text.len()).unwrap_or(u64::MAX));
            }
            _ => {
                return Err("summary compactor returned unsupported output"
                    .to_owned()
                    .into());
            }
        }
    }
    if reasoning_bytes > config.max_output_bytes() {
        return Err("summary compactor reasoning exceeds its byte limit"
            .to_owned()
            .into());
    }
    let Some(message) = message else {
        return Err(LocalSummaryValidationError::MissingNarrative);
    };
    if message.role != tau_proto::ContextRole::Assistant {
        return Err("summary compactor returned an invalid role"
            .to_owned()
            .into());
    }
    let text = message
        .content
        .iter()
        .map(|part| match part {
            tau_proto::ContentPart::Text { text }
            | tau_proto::ContentPart::SyntheticCompactionSummary { text }
            | tau_proto::ContentPart::HarnessInternalText { text, .. } => text.as_str(),
            tau_proto::ContentPart::UrlCitation { .. }
            | tau_proto::ContentPart::CitationMetadataInvalid => "",
        })
        .collect::<String>();
    if u64::try_from(text.len()).unwrap_or(u64::MAX) > config.max_output_bytes() {
        return Err("summary compactor output exceeds its byte limit"
            .to_owned()
            .into());
    }
    if text.trim().is_empty() {
        return Err(LocalSummaryValidationError::EmptyNarrative);
    }
    // Only the provider's bounded final assistant text crosses the private
    // extension seam; reasoning remains absent from semantic history.
    Ok(tau_proto::ContextItem::LocalCompactionNarrative(
        tau_proto::LocalCompactionNarrativeItem { narrative: text },
    ))
}

#[cfg(test)]
fn validate_narrative_output(
    items: Vec<tau_proto::ContextItem>,
    config: super::LocalSummaryCompactionConfig,
) -> Result<tau_proto::ContextItem, LocalSummaryValidationError> {
    validate_resolved_narrative_output(
        items,
        config
            .validated_for(tau_proto::TokenCount::new(8_192))
            .expect("test compaction config limits are valid")
            .expect("test compaction context is positive"),
        0,
    )
}

/// Extension-owned interpretation of one backend attempt.
pub enum PromptAttemptOutcome {
    /// The prompt completed successfully.
    Finished(Box<tau_proto::ProviderResponseFinishedReport>),
    /// A deterministic terminal failure ended an attempt.
    Terminal {
        /// Final protocol event for the failed attempt.
        finished: Box<tau_proto::ProviderResponseFinishedReport>,
        /// Semantic output parsed before the terminal failure.
        progress: tau_provider_chat_completions::SemanticProgress,
    },
    /// The prompt remains pending for extension-owned scheduling.
    Retry {
        /// Closed diagnosis for live retry status only.
        live_detail: Option<tau_provider_chat_completions::RetryDetail>,
        /// Scalar evidence from this response, never a continuation anchor.
        accounting: tau_provider_chat_completions::ResponseAccounting,
        /// Structured scheduler facts.
        decision: tau_provider::retry_policy::RetryDecision,
        /// Semantic output parsed before the retryable failure.
        progress: tau_provider_chat_completions::SemanticProgress,
        /// Whether this attempt crossed provider egress.
        backend_reached: bool,
    },
    /// The active attempt observed cancellation.
    Canceled {
        /// Semantic output parsed before cancellation.
        progress: tau_provider_chat_completions::SemanticProgress,
        /// Attempt correlation and backend reachability.
        facts: tau_provider_chat_completions::AttemptFacts,
    },
}

#[allow(clippy::too_many_arguments)] // Mirrors the stable protocol event without an intermediate policy DTO.
fn finished(
    agent_prompt_id: &tau_proto::AgentPromptId,
    prompt: &tau_proto::AgentPromptCreated,
    base_url: &str,
    output_items: Vec<tau_proto::ContextItem>,
    stop_reason: tau_proto::ProviderStopReason,
    error: Option<String>,
    failure_kind: Option<tau_proto::ProviderFailureKind>,
    usage: Option<tau_proto::ProviderTokenUsage>,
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
            kind: tau_proto::ProviderBackendKind::ChatCompletions,
            base_url: base_url.to_owned(),
            transport: tau_proto::ProviderBackendTransport::HttpSse,
            stale_chain_fallback: false,
        }),
        provider_attempt,
        provider_response_id: None,
        ws_pool_delta: None,
    }
}

#[cfg(test)]
mod tests;
