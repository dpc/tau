//! Shared provider dispatch after private referenced-image materialization.

use super::*;

/// Resolves typed image inputs before any selected adapter or credential work.
pub(super) fn handle_prompt_backend<R, S: ProviderReportSink>(
    agent_prompt_id: &tau_proto::AgentPromptId,
    backend: &PromptBackend,
    prompt: &tau_proto::AgentPromptCreated,
    writer: &mut S,
    retry_ctx: &mut R,
    context: ChatGptPromptExecutionContext<'_>,
    on_quota: &mut impl FnMut(&tau_provider_codex::RollingQuotaObservation),
) -> Result<Option<PromptAttemptRetry>, Box<dyn Error>>
where
    R: TurnAbort,
{
    // Do not resolve even a prepared key for a route without native audio.
    let accepts_audio = matches!(backend,
        PromptBackend::ForwardedChatgpt(config) | PromptBackend::Responses(config)
            if config.supports_audio_tool_results());
    let projected = (!accepts_audio && prompt.context.has_audio()).then(|| {
        let mut owned = prompt.clone();
        owned.context.omit_audio();
        owned
    });
    let prompt = projected.as_ref().unwrap_or(prompt);
    // Reject a malformed compaction trigger before resolving its image
    // references.
    if let PromptBackend::ChatCompletions {
        provider,
        model_index,
    } = backend
        && prompt.operation == tau_proto::PromptOperation::StandaloneCompaction
        && provider.models[*model_index].supports_image_tool_results(provider)
        && prompt.has_image_references()
        && chat_completions::resolved_local_summary_compaction(
            provider.models[*model_index].local_summary_compaction,
            &provider.models[*model_index],
        )
        .is_some()
        && let Err(reason) =
            tau_provider::local_summary_compaction::validate_trailing_trigger(&prompt.context)
    {
        if retry_ctx.is_aborted() {
            return finish_canceled_attempt(
                agent_prompt_id,
                prompt,
                writer,
                false,
                context.prior_backend.cloned(),
                context.logical_attempt.provider_attempt(),
            );
        }
        let mut finished = simple_finished(
            agent_prompt_id.clone(),
            prompt.agent_id.clone(),
            prompt.originator.clone(),
            reason,
        );
        finished.failure_kind = Some(tau_proto::ProviderFailureKind::RequestRejected);
        finished.backend = context.prior_backend.cloned();
        finished.provider_attempt = context.logical_attempt.provider_attempt();
        return finish_terminal_attempt(agent_prompt_id, prompt, writer, finished, false);
    }
    let consumes_images = match backend {
        PromptBackend::ForwardedChatgpt(config) | PromptBackend::Responses(config) => {
            config.supports_image_tool_results()
        }
        PromptBackend::ChatCompletions {
            provider,
            model_index,
        } => provider.models[*model_index].supports_image_tool_results(provider),
        PromptBackend::Grok {
            profile,
            model_index,
        } => profile.models[*model_index].native_tool_images,
        PromptBackend::ChatGptPlan { .. }
        | PromptBackend::PublicResponses { .. }
        | PromptBackend::Unavailable { .. } => false,
    };
    // Grok's native opt-in covers paired outputs only. Keep the omission
    // marker but remove background fetch authority before request admission.
    let paired_only = (matches!(backend, PromptBackend::Grok { .. })
        && consumes_images
        && prompt.has_image_references())
    .then(|| {
        let mut owned = prompt.clone();
        for block in &mut owned.context.blocks {
            let items = match block {
                tau_proto::ContextBlock::UserInput(block) => &mut block.items,
                tau_proto::ContextBlock::AssistantResponse(block) => &mut block.output_items,
                tau_proto::ContextBlock::ToolResults(_) => continue,
            };
            for item in items {
                if let tau_proto::ContextItem::Message(message) = item {
                    for part in &mut message.provider_content {
                        part.clear_payload();
                    }
                }
            }
        }
        owned
    });
    let prompt = paired_only.as_ref().unwrap_or(prompt);
    let mut resolved_prompt = None;
    if consumes_images
        && prompt.has_image_references()
        && let Some(resolver) = context.image_resolution
    {
        let mut resolved = prompt.clone();
        if resolver
            .resolve(&mut resolved.context, &resolved.session_id, retry_ctx)
            .is_ok()
        {
            resolved_prompt = Some(resolved);
        }
    }
    let prompt = resolved_prompt.as_ref().unwrap_or(prompt);
    if consumes_images && prompt.has_image_references() {
        if retry_ctx.is_aborted() {
            return finish_canceled_attempt(
                agent_prompt_id,
                prompt,
                writer,
                false,
                None,
                context.logical_attempt.provider_attempt(),
            );
        }
        let mut finished = simple_finished(
            agent_prompt_id.clone(),
            prompt.agent_id.clone(),
            prompt.originator.clone(),
            "prepared image content is unavailable or invalid",
        );
        finished.failure_kind = Some(tau_proto::ProviderFailureKind::RequestRejected);
        finished.provider_attempt = context.logical_attempt.provider_attempt();
        return finish_terminal_attempt(agent_prompt_id, prompt, writer, finished, false);
    }
    match backend {
        PromptBackend::ChatGptPlan {
            profile,
            model_index,
        } => {
            let selected = profile
                .credential
                .as_ref()
                .ok_or("ChatGPT registration is missing")?;
            let session = profile
                .session
                .as_ref()
                .ok_or("ChatGPT credential owner unavailable")?;
            let credential = session.credential(selected, context.runtime.network(), &mut || {
                TurnAbort::is_aborted(retry_ctx)
            });
            let credential = match credential {
                Ok(credential) => credential,
                Err(reason) => {
                    return public_backends::finish_chatgpt_credential_failure(
                        agent_prompt_id,
                        prompt,
                        reason,
                        writer,
                        retry_ctx,
                        context,
                    );
                }
            };
            let mut provider = profile.responses();
            provider.api_key = credential.access_token()?.to_owned();
            handle_public_responses_backend(
                agent_prompt_id,
                prompt,
                &provider,
                &provider.models[*model_index],
                responses::Route::ChatGptPlan,
                writer,
                retry_ctx,
                context,
            )
        }
        PromptBackend::Grok {
            profile,
            model_index,
        } => {
            let provider = profile.responses();
            handle_public_responses_backend(
                agent_prompt_id,
                prompt,
                &provider,
                &provider.models[*model_index],
                responses::Route::Grok(&profile.models[*model_index]),
                writer,
                retry_ctx,
                context,
            )
        }
        PromptBackend::Unavailable { .. } => Ok(Some(PromptAttemptRetry {
            terminal_accounting: None,
            ws_pool_delta: None,
            decision: RetryDecision::new(RetryClass::Auth),
            live_detail: None,
            canonical_unauthorized: false,
            terminal_backend: None,
        })),
        PromptBackend::ForwardedChatgpt(config) | PromptBackend::Responses(config) => {
            handle_prompt(
                agent_prompt_id,
                config,
                prompt,
                writer,
                retry_ctx,
                context,
                on_quota,
            )
        }
        PromptBackend::ChatCompletions {
            provider,
            model_index,
        } => handle_chat_completions_backend(
            agent_prompt_id,
            prompt,
            provider,
            &provider.models[*model_index],
            writer,
            retry_ctx,
            context,
        ),
        PromptBackend::PublicResponses {
            provider,
            model_index,
        } => handle_public_responses_backend(
            agent_prompt_id,
            prompt,
            provider,
            &provider.models[*model_index],
            responses::Route::Generic,
            writer,
            retry_ctx,
            context,
        ),
    }
}
