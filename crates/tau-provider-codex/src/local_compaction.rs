//! Tau-owned Codex summary lowering and private terminal validation.

use std::sync::Arc;

use tau_provider::cache_diagnostic::CacheDiagnostics;
use tau_provider::{local_summary_compaction, provider_attempt_timing as attempt_timing};

use crate::attempt_failure::{AttemptFailureEvidence, ProviderEvidenceMode};
use crate::cache_diagnostic::{CacheAttempt, CompactEvidence};
use crate::common::{LlmError, OutputItemAccumulator};
use crate::{
    AttemptOperation, CodexError, CodexRuntime, CompactOutcome, LogicalAttempt, Prompt,
    ProviderAttemptContext, ResolvedConfig, ResponseAccounting, ResponseMode, StreamState,
    StreamUpdate, TurnAbort, private_trace,
};

impl CodexRuntime {
    /// Execute one local-summary request for the original standalone
    /// transaction.
    ///
    /// Pre-output transient failures return to the bounded logical scheduler.
    /// No transparent repair follows this attempt. Once semantic output is
    /// accepted, failure is terminal at this adapter. Only a clean completed
    /// but unusable narrative carries typed authority for a harness-owned
    /// smaller-prefix successor. All semantic output stays private until the
    /// complete narrative passes validation.
    pub fn local_compact_numbered(
        &self,
        agent_prompt_id: &str,
        logical_attempt: LogicalAttempt,
        config: &ResolvedConfig,
        request: &Prompt<'_>,
        summary_time: tau_proto::UnixMicros,
        abort: &mut impl TurnAbort,
    ) -> CompactOutcome {
        let mut trace = private_trace::AttemptTrace::selected_for_capture(
            private_trace::Backend::Codex,
            private_trace::Transport::Websocket,
            request.debug_provider_requests,
        );
        if abort.is_aborted() {
            let outcome = CompactOutcome::Canceled {
                backend_reached: false,
            };
            finish_local_timing(
                &mut trace,
                agent_prompt_id,
                logical_attempt,
                config,
                request,
                None,
                &outcome,
            );
            return outcome;
        }
        let mut context = request.context.clone();
        if let Err(error) =
            local_summary_compaction::replace_trailing_trigger_at(&mut context, summary_time)
        {
            let outcome = invalid_output(LlmError::InvalidResponse(error.to_owned()), false);
            finish_local_timing(
                &mut trace,
                agent_prompt_id,
                logical_attempt,
                config,
                request,
                None,
                &outcome,
            );
            return outcome;
        }
        let summary_request = Prompt {
            system_prompt: request.system_prompt,
            context: &context,
            tools: request.tools,
            hosted_tools: request.hosted_tools,
            params: request.params,
            tool_choice: tau_proto::ToolChoice::None,
            compaction: None,
            originator: request.originator,
            session_id: request.session_id,
            agent_id: request.agent_id,
            debug_provider_requests: request.debug_provider_requests,
        };
        let mut attempt = ProviderAttemptContext::new(AttemptOperation::Compact, logical_attempt);
        let metadata_enabled = self
            .cache_diagnostics
            .get_or_init(Default::default)
            .get(&config.wire().profile_namespace)
            .copied()
            .unwrap_or_default()
            == CacheDiagnostics::Metadata;
        let diagnostic = CacheAttempt::new(
            agent_prompt_id,
            &summary_request,
            logical_attempt.get(),
            metadata_enabled,
        )
        .map(CacheAttempt::standalone_compaction)
        .map(Arc::new);
        attempt.correlation().diagnostic = diagnostic.clone();
        let mut backend_reached = false;
        let result = self.stream(
            agent_prompt_id,
            config.wire(),
            &summary_request,
            ResponseMode::LocalSummary,
            attempt.correlation(),
            abort,
            &mut |update| {
                if matches!(update, StreamUpdate::Dispatched(_)) {
                    backend_reached = true;
                }
            },
            &mut trace,
        );
        let mut evidence = CompactEvidence::default();
        if metadata_enabled && diagnostic.is_some() {
            evidence.observe(config.wire(), &result);
        }
        let outcome = if abort.is_aborted() || matches!(result, Err(LlmError::Canceled)) {
            CompactOutcome::Canceled { backend_reached }
        } else {
            match result {
                Ok(dispatch) => {
                    let mut state = dispatch.state;
                    let usage = state.usage();
                    let provider_response_id = state.response_id.take();
                    let terminal_event = state.provider_terminal_event.take();
                    let with_accounting = |error: LlmError, usage: Option<_>| {
                        if usage.is_none() && provider_response_id.is_none() {
                            return error;
                        }
                        // Never attach the private summary output or reasoning
                        // to a local error.
                        let event_type = terminal_event
                            .as_ref()
                            .and_then(|event| event["type"].as_str());
                        let evidence = AttemptFailureEvidence::provider_with_mode(
                            &serde_json::json!({"type": event_type}),
                            ProviderEvidenceMode::LiveOnly,
                        );
                        error.observed_response(
                            evidence,
                            Some(ResponseAccounting {
                                usage,
                                provider_response_id,
                            }),
                        )
                    };
                    match validate_narrative(state) {
                        Ok(narrative) => {
                            let mut replacement = [narrative.replacement_item()];
                            tau_proto::project_compaction_recap(
                                &mut replacement[0],
                                tau_proto::compaction_recap_sizing_time(),
                            );
                            let output_items =
                                vec![tau_proto::ContextItem::LocalCompactionNarrative(narrative)];
                            match crate::responses::compaction_input_bytes(
                                config.wire(),
                                request,
                                &replacement,
                            ) {
                                Ok(input_bytes) => CompactOutcome::Finished {
                                    output_items,
                                    input_bytes,
                                    usage,
                                },
                                Err(error) => CompactOutcome::Terminal {
                                    error: CodexError::compact_terminal(
                                        with_accounting(error, usage),
                                        crate::SemanticProgress::Parsed,
                                    ),
                                    backend_reached,
                                },
                            }
                        }
                        Err(error) => {
                            invalid_output(with_accounting(error, usage), backend_reached)
                        }
                    }
                }
                Err(error) => match (error.retry_decision(), attempt.progress()) {
                    (Some(decision), crate::SemanticProgress::None) => {
                        attempt.finalize_retry_failure(crate::attempt_context::RetryFailureInput {
                            agent_prompt_id,
                            request,
                            decision: &decision,
                            evidence: error.evidence(),
                            access_token: config.wire().api_key.as_str(),
                            account_id: config.wire().account_id.as_deref(),
                        });
                        CompactOutcome::Retry {
                            decision,
                            backend_reached,
                            accounting: error.response_accounting().cloned(),
                        }
                    }
                    _ => CompactOutcome::Terminal {
                        error: CodexError::compact_terminal(error, attempt.progress()),
                        backend_reached,
                    },
                },
            }
        };
        if let Some(diagnostic) = diagnostic {
            diagnostic.finish_compact(&outcome, evidence, attempt.snapshot(), config.wire());
        }
        finish_local_timing(
            &mut trace,
            agent_prompt_id,
            logical_attempt,
            config,
            request,
            Some(&mut attempt),
            &outcome,
        );
        outcome
    }
}

/// Finalize one local-summary timing record without changing compaction
/// outcome.
fn finish_local_timing(
    trace: &mut Option<private_trace::AttemptTrace>,
    agent_prompt_id: &str,
    logical_attempt: LogicalAttempt,
    config: &ResolvedConfig,
    request: &Prompt<'_>,
    mut attempt: Option<&mut ProviderAttemptContext>,
    outcome: &CompactOutcome,
) {
    let Some(trace) = trace.take() else {
        return;
    };
    let trace_outcome = match outcome {
        CompactOutcome::Finished { .. } => private_trace::Outcome::Completed,
        CompactOutcome::Canceled { .. } => private_trace::Outcome::Canceled,
        CompactOutcome::Retry { .. } => private_trace::Outcome::Retryable,
        CompactOutcome::Terminal { .. } | CompactOutcome::RouteUnavailable { .. } => {
            private_trace::Outcome::Failed
        }
    };
    let timing = trace.finish_with_timing(trace_outcome);
    if !request.debug_provider_requests {
        return;
    }
    let Ok(agent_prompt_id) = tau_proto::AgentPromptId::parse(agent_prompt_id) else {
        return;
    };
    let snapshot = attempt.as_ref().map(|attempt| attempt.snapshot());
    let repair_reason = attempt
        .as_mut()
        .map_or("none", |attempt| attempt.correlation().repair_reason());
    attempt_timing::submit(
        attempt_timing::CaptureMetadata {
            session_id: request.session_id,
            agent_prompt_id: &agent_prompt_id,
            model: &config.wire().model_id,
            profile: Some(config.wire().profile_namespace.as_str()),
            operation: "compact",
            logical_attempt: Some(logical_attempt.get()),
            attempt_id: snapshot.and_then(|snapshot| snapshot.attempt_id.map(|id| id.to_hex())),
            final_wire_dispatch_index: snapshot
                .filter(|snapshot| snapshot.wire_dispatches() > 0)
                .map(|snapshot| snapshot.wire_dispatches()),
            repair_reason,
            facts: attempt_timing::AttemptFacts {
                usage: match outcome {
                    CompactOutcome::Finished { usage, .. } => usage
                        .as_ref()
                        .map(attempt_timing::ResponseUsage::from_provider),
                    _ => None,
                },
                response_mode: Some(attempt_timing::ResponseMode::LocalSummary),
                backend_reached: Some(match outcome {
                    CompactOutcome::Finished { .. } => true,
                    CompactOutcome::Canceled { backend_reached }
                    | CompactOutcome::Retry {
                        backend_reached, ..
                    }
                    | CompactOutcome::Terminal {
                        backend_reached, ..
                    }
                    | CompactOutcome::RouteUnavailable {
                        backend_reached, ..
                    } => *backend_reached,
                }),
                ..attempt_timing::AttemptFacts::default()
            },
        },
        timing,
    );
}

/// Reject raw tool/unknown slots too, including incomplete calls that ordinary
/// inference intentionally drops. Reasoning is bounded and discarded, never
/// incorporated in the accepted narrative.
pub(crate) fn validate_narrative(
    state: StreamState,
) -> Result<tau_proto::LocalCompactionNarrativeItem, LlmError> {
    let limit = tau_proto::LOCAL_COMPACTION_NARRATIVE_MAX_BYTES;
    let mut reasoning_bytes = state.reasoning_summary_bytes();
    if limit < reasoning_bytes {
        return Err(LlmError::InvalidResponse(
            "summary compactor reasoning exceeds its byte limit".to_owned(),
        ));
    }
    let mut narrative = None;
    for item in state.output_items {
        match item {
            OutputItemAccumulator::Empty => {}
            OutputItemAccumulator::Reasoning(item) => {
                reasoning_bytes = reasoning_bytes.saturating_add(item.raw_json().len());
                if limit < reasoning_bytes {
                    return Err(LlmError::InvalidResponse(
                        "summary compactor reasoning exceeds its byte limit".to_owned(),
                    ));
                }
            }
            OutputItemAccumulator::Message(message) if narrative.is_none() => {
                narrative = Some(message.text);
            }
            _ => {
                return Err(LlmError::InvalidResponse(
                    "summary compactor returned unsupported output".to_owned(),
                ));
            }
        }
    }
    let Some(narrative) = narrative else {
        return Err(LlmError::ProviderFailure(
            tau_proto::ProviderFailureKind::LocalSummaryUnusable,
            "summary compactor did not return exactly one message".to_owned(),
        ));
    };
    if narrative.len() > limit {
        return Err(LlmError::InvalidResponse(
            "summary compactor output exceeds its byte limit".to_owned(),
        ));
    }
    if narrative.trim().is_empty() {
        return Err(LlmError::ProviderFailure(
            tau_proto::ProviderFailureKind::LocalSummaryUnusable,
            "summary compactor output is empty".to_owned(),
        ));
    }
    Ok(tau_proto::LocalCompactionNarrativeItem { narrative })
}

/// Construct a content-free terminal validation failure.
fn invalid_output(error: LlmError, backend_reached: bool) -> CompactOutcome {
    CompactOutcome::Terminal {
        error: CodexError(error),
        backend_reached,
    }
}

/// Reject other semantic output before ordinary projection can drop it or
/// overwrite its slot. Provider errors retain ordinary error-first semantics.
pub(crate) fn validate_event(event: &serde_json::Value) -> Result<(), LlmError> {
    let kind = event["type"].as_str().unwrap_or("");
    let valid = match kind {
        "error" | "response.failed" | "response.incomplete" => true,
        "response.output_item.added" | "response.output_item.done" => {
            valid_summary_item(&event["item"])
        }
        "response.content_part.added" | "response.content_part.done" => {
            valid_summary_part(&event["part"])
        }
        "response.completed" | "response.done" => {
            event["response"].get("output").is_none_or(|items| {
                items.as_array().is_some_and(|items| {
                    items.iter().all(valid_summary_item)
                        && items
                            .iter()
                            .filter(|item| item["type"] == "reasoning")
                            .map(reasoning_item_bytes)
                            .fold(0_usize, usize::saturating_add)
                            <= tau_proto::LOCAL_COMPACTION_NARRATIVE_MAX_BYTES
                })
            })
        }
        "response.created" | "response.in_progress" | "response.queued" => true,
        kind if kind.starts_with("response.output_text.")
            || kind.starts_with("response.reasoning_") =>
        {
            true
        }
        "response.function_call_arguments.delta"
        | "response.function_call_arguments.done"
        | "response.custom_tool_call_input.delta"
        | "response.custom_tool_call_input.done"
        | "response.web_search_call.in_progress"
        | "response.web_search_call.searching"
        | "response.web_search_call.completed"
        | "response.refusal.delta"
        | "response.refusal.done" => false,
        _ => true,
    };
    if valid {
        Ok(())
    } else {
        Err(LlmError::InvalidResponse(
            "summary compactor returned unsupported output".to_owned(),
        ))
    }
}

/// Only ordinary assistant text and discarded provider reasoning may enter a
/// summary stream; known tool calls and refusals are terminal. Unknown elements
/// are ignored rather than interpreted as summary output.
fn valid_summary_item(item: &serde_json::Value) -> bool {
    match item["type"].as_str() {
        Some("reasoning") => {
            !tau_provider::local_summary_compaction::reasoning_has_refusal(item)
                && reasoning_item_bytes(item) <= tau_proto::LOCAL_COMPACTION_NARRATIVE_MAX_BYTES
        }
        Some("message") => {
            item["role"].as_str() == Some("assistant")
                && item.get("content").is_none_or(|content| {
                    content
                        .as_array()
                        .is_some_and(|parts| parts.iter().all(valid_summary_part))
                })
        }
        Some("function_call" | "custom_tool_call" | "web_search_call" | "compaction") => false,
        _ => true,
    }
}

/// Validate recognized content without assigning meaning to future part kinds.
fn valid_summary_part(part: &serde_json::Value) -> bool {
    match part["type"].as_str() {
        Some("output_text") => part["text"].is_string(),
        Some("refusal") => false,
        _ => true,
    }
}

/// Skip unknown output items before ordinary opaque replay projection can
/// replace a recognized summary slot. Ordinary inference keeps its opaque
/// fidelity; standalone summaries accept only their known narrative.
pub(crate) fn ignore_event(event: &serde_json::Value, state: &mut StreamState) -> bool {
    if matches!(
        event["type"].as_str(),
        Some(
            "response.content_part.added"
                | "response.content_part.done"
                | "response.reasoning_summary_part.added"
                | "response.reasoning_summary_part.done"
        )
    ) && !matches!(
        event["part"]["type"].as_str(),
        Some("output_text" | "text" | "refusal" | "reasoning_text" | "summary_text")
    ) {
        state
            .unknown
            .observe("codex.summary_part", event["part"]["type"].as_str());
        return true;
    }
    if matches!(
        event["type"].as_str(),
        Some("response.output_item.added" | "response.output_item.done")
    ) && !matches!(
        event["item"]["type"].as_str(),
        Some(
            "message"
                | "reasoning"
                | "function_call"
                | "custom_tool_call"
                | "web_search_call"
                | "compaction"
        )
    ) {
        state
            .unknown
            .observe("codex.summary_item", event["item"]["type"].as_str());
        return true;
    }
    event["type"] == "response.output_item.done"
        && crate::responses::ignore_replay_only_summary_message(event, state)
}

/// Count the whole discarded reasoning item, including opaque/encrypted fields,
/// independently of token usage. Failure to encode cannot authorize acceptance.
fn reasoning_item_bytes(item: &serde_json::Value) -> usize {
    serde_json::to_vec(item).map_or(usize::MAX, |bytes| bytes.len())
}

#[cfg(test)]
mod tests;
