//! Stages and atomically publishes selected transcript provider finals.

use std::ops::Range;

use tau_proto::response_trailer::OmittedText;

use super::*;
use crate::markdown_render::is_markdown_link_to;
use crate::turn_stats_projection::{
    CacheEstimateContext, TurnStatsPredecessor, TurnStatsUsageProjection,
};

#[cfg(test)]
mod tests;

/// Expensive, immutable presentation work prepared before a final is published.
pub(super) struct FinishedResponseProjection {
    /// Final reasoning text and its settled history block.
    thinking: Option<(String, tau_cli_term::StyledBlock)>,
    /// Complete user assistant text for transcript retention and external
    /// editor publication.
    editor_response: Option<(String, Option<String>)>,
    /// Settled durable items in provider output order.
    items: Vec<FinishedContextProjection>,
    /// Number of declared calls, including length-truncated calls.
    declared_tool_calls: usize,
    /// Number of calls admitted for placeholder execution.
    admitted_tool_calls: usize,
    /// Number of admitted calls included in tool summary rows.
    summarized_tool_calls: usize,
    /// Optional settled response placeholder.
    placeholder: Option<tau_cli_term::StyledBlock>,
    /// Turn latency sampled before the short publication commit.
    turn_latency: Option<Duration>,
    /// Optional minimal usage projection and its already-rendered settled
    /// block.
    turn_stats: Option<(TurnStatsPresentationProjection, tau_cli_term::StyledBlock)>,
    /// The current terminal's cache comparison scope for the next turn.
    cache_estimate_context: Option<CacheEstimateContext>,
    /// Settled status block built from the projected final logical state.
    status_block: Option<tau_cli_term::StyledBlock>,
}

/// One classified, staged durable provider output item.
enum FinishedContextProjection {
    /// Settled assistant message block.
    Message(tau_cli_term::OutputBlock),
    /// Tool placeholder retained until its lifecycle starts.
    ToolCall {
        /// Call id retained for placeholder publication and lifecycle
        /// correlation.
        call_id: tau_proto::ToolCallId,
        /// Tool name retained for generic placeholder classification.
        name: tau_proto::ToolName,
        /// Whether the stop reason permits an executable placeholder.
        admitted: bool,
        /// Invocation diagnostics excluded from compact and summary modes.
        invocation_display: Option<Box<tau_proto::ToolUseState>>,
    },
    /// Settled provider compaction marker.
    Compaction(tau_cli_term::StyledBlock),
}

impl EventRenderer {
    /// Returns direct layout and ownership evidence for retained turn-stat
    /// state.
    #[cfg(test)]
    pub(crate) fn turn_stats_retention_evidence_for_test(
        &self,
    ) -> (usize, usize, bool, usize, bool) {
        let entries = self.transcript.history.turn_stats_history.len();
        (
            entries,
            entries * std::mem::size_of::<TurnStatsBlockEntry>(),
            std::mem::needs_drop::<TurnStatsBlockEntry>(),
            std::mem::size_of::<TurnStatsPresentationProjection>(),
            std::mem::needs_drop::<TurnStatsPresentationProjection>(),
        )
    }

    /// Re-renders retained turn-stat projections for exact differential tests.
    #[cfg(test)]
    pub(crate) fn retained_turn_stats_blocks_for_test(&self) -> Vec<tau_cli_term::StyledBlock> {
        self.transcript
            .history
            .turn_stats_history
            .iter()
            .map(|entry| {
                render_turn_stats_projection_block(&self.resources.theme, &entry.projection)
            })
            .collect()
    }

    /// Returns placeholder history identities in caller-supplied call order.
    #[cfg(test)]
    pub(crate) fn tool_placeholder_ids_for_test(&self, call_ids: &[&str]) -> Vec<u64> {
        call_ids
            .iter()
            .map(|call_id| {
                self.transcript.runtime.tool_calls[*call_id]
                    .history_block_id
                    .expect("tool placeholder history")
                    .0
            })
            .collect()
    }

    pub(super) fn handle_provider_response_finished(
        &mut self,
        finished: &tau_proto::ProviderResponseFinished,
        recorded_at: UnixMicros,
        terminal_tool_calls: &TerminalToolCalls,
    ) {
        self.retire_retry_predecessors(&finished.agent_prompt_id);
        let is_standalone = self
            .transcript
            .runtime
            .prompts
            .get(&finished.agent_prompt_id)
            .is_some_and(|state| state.is_standalone_compaction);
        if is_standalone {
            self.transcript.history.turn_stats_predecessor = None;
            // Provider completion is not durable replacement success. Retain
            // the private marker and counts until the canonical transaction
            // terminal, even if a provider terminal is delivered separately.
            return;
        }
        let projection = self.staged_finished_response.take().unwrap_or_else(|| {
            self.stage_finished_response(finished, terminal_tool_calls, recorded_at)
        });
        self.commit_finished_response(finished, projection);
    }

    /// Prepares settled blocks and classifications without changing visible
    /// state.
    pub(super) fn stage_finished_response(
        &mut self,
        finished: &tau_proto::ProviderResponseFinished,
        terminal_tool_calls: &TerminalToolCalls,
        recorded_at: UnixMicros,
    ) -> FinishedResponseProjection {
        let prompt_state = self
            .transcript
            .runtime
            .prompts
            .get(&finished.agent_prompt_id);
        let turn_latency = prompt_state
            .and_then(|state| state.started_at)
            .map(|started_at| started_at.elapsed());
        let cache_estimate_context = cache_estimate_context(
            prompt_state.and_then(|state| state.model.as_ref()),
            prompt_state.and_then(|state| state.model_params),
            finished,
        );
        let retain_thinking = self.presentation.show_thinking || !self.presentation.verbose_mode;
        #[cfg(test)]
        let mut reasoning_concat_allocations = 0;
        let thinking = retain_thinking
            .then(|| {
                reasoning_text_from_output_items(
                    &finished.output_items,
                    #[cfg(test)]
                    &mut reasoning_concat_allocations,
                )
                .or_else(|| {
                    prompt_state
                        .and_then(|state| state.thinking_text.as_deref())
                        .map(Cow::Borrowed)
                })
            })
            .flatten()
            .map(|text| {
                #[cfg(test)]
                {
                    self.editor
                        .final_semantic_projection
                        .reasoning_materializations += 1;
                    self.editor
                        .final_semantic_projection
                        .reasoning_concat_allocations += reasoning_concat_allocations;
                }
                let display = if self.presentation.verbose_mode && self.presentation.show_thinking {
                    text.as_ref()
                } else {
                    ""
                };
                let block = render_thinking_block(
                    &self.resources.theme,
                    &self.resources.markers.thinking,
                    display,
                    self.presentation.osc8_links,
                );
                (text.into_owned(), block)
            });
        #[cfg(test)]
        let mut assistant_concat_allocations = 0;
        let editor_response = (finished.originator.is_user()
            && finished.stop_reason != tau_proto::ProviderStopReason::Continue)
            .then(|| {
                assistant_text_from_output_items(
                    &finished.output_items,
                    #[cfg(test)]
                    &mut assistant_concat_allocations,
                )
                .map(|text| {
                    #[cfg(test)]
                    {
                        self.editor
                            .final_semantic_projection
                            .assistant_materializations += 1;
                        self.editor
                            .final_semantic_projection
                            .assistant_concat_allocations += assistant_concat_allocations;
                    }
                    let retained = text.into_owned();
                    let published = (!self.editor.suppress_editor_context_publish).then(|| {
                        #[cfg(test)]
                        {
                            self.editor
                                .final_semantic_projection
                                .editor_publication_clones += 1;
                            self.editor
                                .final_semantic_projection
                                .editor_publication_clone_bytes += retained.len() as u64;
                        }
                        retained.clone()
                    });
                    (retained, published)
                })
            })
            .flatten();
        let items = self.stage_finished_context_items(finished, terminal_tool_calls);
        let placeholder = self.stage_finished_placeholder(finished, terminal_tool_calls);
        let turn_stats = finished.usage.as_ref().map(|usage| {
            let mut cumulative = self.transcript.status.cumulative_agent_token_usage;
            Self::add_finished_token_usage(&mut cumulative, usage);
            let previous = self.transcript.history.turn_stats_predecessor.as_ref();
            let usage = TurnStatsUsageProjection::from(usage)
                .with_cache_baseline(previous, cache_estimate_context.as_ref());
            let projection = TurnStatsPresentationProjection {
                finished_local_time: local_turn_time(recorded_at),
                usage,
                cumulative_usage: cumulative.into(),
                new_prompt_tokens: usage.new_prompt_tokens(previous),
                turn_latency,
                total_latency: Some(
                    self.transcript.status.cumulative_agent_latency
                        + turn_latency.unwrap_or_default(),
                ),
            };
            let block = if self.presentation.verbose_mode && self.presentation.show_turn_stats {
                render_turn_stats_projection_block(&self.resources.theme, &projection)
            } else {
                Self::empty_block()
            };
            (projection, block)
        });
        let declared_tool_calls = terminal_tool_calls.len();
        let admitted_tool_calls = terminal_tool_calls.admitted_len();
        let summarized_tool_calls = if finished.full_tool_call_displays.is_empty() {
            admitted_tool_calls
        } else {
            items
                .iter()
                .filter(|item| {
                    matches!(
                        item,
                        FinishedContextProjection::ToolCall {
                            admitted: true,
                            invocation_display: None,
                            ..
                        }
                    )
                })
                .count()
        };
        let status_block = self.stage_finished_status_block(
            finished,
            terminal_tool_calls,
            admitted_tool_calls,
            turn_latency,
        );
        #[cfg(test)]
        if let Some(hook) = &self.finished_staging_hook {
            hook();
        }
        FinishedResponseProjection {
            thinking,
            editor_response,
            items,
            declared_tool_calls,
            admitted_tool_calls,
            summarized_tool_calls,
            placeholder,
            turn_latency,
            turn_stats,
            cache_estimate_context,
            status_block: Some(status_block),
        }
    }

    /// Builds status from the final logical values without publishing them.
    pub(super) fn stage_finished_status_block(
        &mut self,
        finished: &tau_proto::ProviderResponseFinished,
        terminal_tool_calls: &TerminalToolCalls,
        admitted_tool_calls: usize,
        turn_latency: Option<Duration>,
    ) -> tau_cli_term::StyledBlock {
        let original_status = self.transcript.status.clone();
        let original_active_prompts = self.watches.active_agent_prompts.clone();

        self.transcript
            .status
            .agent_activity
            .finish_prompt_with_tool_call_ids(
                &finished.agent_prompt_id,
                terminal_tool_calls.call_ids(),
            );
        self.watches.active_agent_prompts.retain(|_, prompts| {
            prompts.remove(&finished.agent_prompt_id);
            !prompts.is_empty()
        });
        self.transcript.status.main_agent_turn_active = !terminal_tool_calls.is_empty()
            || !self.transcript.status.main_backgrounded_tools.is_empty();
        self.transcript.status.main_tools_total += admitted_tool_calls as u64;
        self.transcript.status.main_tools_visible = admitted_tool_calls != 0;
        if let Some(latency) = turn_latency {
            self.transcript.status.cumulative_agent_latency += latency;
        }
        if let Some(usage) = &finished.usage {
            Self::add_finished_token_usage(
                &mut self.transcript.status.cumulative_agent_token_usage,
                usage,
            );
        }
        let block = self.build_model_status_block();

        self.transcript.status = original_status;
        self.watches.active_agent_prompts = original_active_prompts;
        block
    }

    /// Applies one selected transcript's complete final projection.
    fn commit_finished_response(
        &mut self,
        finished: &tau_proto::ProviderResponseFinished,
        mut projection: FinishedResponseProjection,
    ) {
        self.watches
            .finished_provider_prompts
            .insert(finished.agent_prompt_id.clone());
        let prompt_state = self.take_finished_prompt_state(finished, projection.turn_latency);
        self.finalize_finished_thinking_block(
            prompt_state.thinking_block_id,
            projection.thinking.take(),
        );
        self.finalize_finished_compaction_block(prompt_state.compaction_block_id);
        self.finalize_finished_response_block(prompt_state.response_block_id);
        #[cfg(test)]
        self.run_finished_commit_hook();

        self.record_finished_assistant_context(projection.editor_response.take());
        self.record_finished_turn_stats(
            projection.turn_stats.take(),
            projection.cache_estimate_context.take(),
        );
        let status_block = projection
            .status_block
            .take()
            .expect("finished response status was staged");
        let outer_turn = self
            .transcript
            .runtime
            .codemode_outer_turns
            .remove(&finished.agent_prompt_id);
        self.render_user_provider_response_items(finished, projection, outer_turn);
        self.publish_model_status_block(status_block);
        #[cfg(test)]
        if let Some(hook) = &self.finished_published_hook {
            hook();
        }
    }

    fn take_finished_prompt_state(
        &mut self,
        finished: &tau_proto::ProviderResponseFinished,
        turn_latency: Option<Duration>,
    ) -> PromptState {
        // Drain the whole per-prompt state in one shot — every field tracked
        // through the stream is consumed here.
        self.retire_provider_native_tools_for_prompt(&finished.agent_prompt_id);
        let prompt_state = self
            .transcript
            .runtime
            .prompts
            .remove(&finished.agent_prompt_id)
            .unwrap_or_default();
        if let Some(latency) = turn_latency {
            self.transcript.status.cumulative_agent_latency += latency;
        }
        prompt_state
    }

    fn finalize_finished_thinking_block(
        &mut self,
        thinking_block_id: Option<tau_cli_term::BlockId>,
        thinking: Option<(String, tau_cli_term::StyledBlock)>,
    ) {
        // Finalize the thinking block above the response, using the final
        // item-model reasoning text or the latest streamed snapshot if one was
        // captured.
        if let Some(tbid) = thinking_block_id {
            self.resources.handle.remove_block(tbid);
        }
        if let Some((thinking, block)) = thinking {
            let bid = self.resources.handle.print_output("agent-thinking", block);
            self.transcript
                .history
                .thinking_history
                .push(ThinkingBlockEntry {
                    block_id: bid,
                    text: thinking,
                });
        }
    }

    fn finalize_finished_compaction_block(
        &mut self,
        compaction_block_id: Option<tau_cli_term::BlockId>,
    ) {
        if let Some(block_id) = compaction_block_id {
            self.resources.handle.remove_block(block_id);
        }
    }

    fn finalize_finished_response_block(
        &mut self,
        response_block_id: Option<tau_cli_term::BlockId>,
    ) {
        if let Some(bid) = response_block_id {
            self.resources.handle.remove_block(bid);
        }
    }

    /// Publish the assistant message in its owning transcript without
    /// retiring another provider attempt or advancing its usage baseline.
    pub(super) fn render_exec_final(&mut self, text: &str) {
        let block = self.finished_message_block(text);
        let published = (!self.editor.suppress_editor_context_publish).then(|| text.to_owned());
        self.set_main_agent_turn_active(false);
        self.finish_prompt_tool_summary();
        self.record_finished_assistant_context(Some((text.to_owned(), published)));
        self.resources.handle.print_output("agent-response", block);
        self.resources.handle.redraw();
    }

    /// Freeze the same presentation inputs that eager rendering used at
    /// publication. Only the redraw owner needs the transient styled spans.
    pub(super) fn finished_message_block(
        &self,
        text: impl Into<String>,
    ) -> tau_cli_term::OutputBlock {
        let text = text.into();
        let theme = self.resources.theme.clone();
        let markers = self.resources.markers.clone();
        let osc8_links = self.presentation.osc8_links;
        tau_cli_term::OutputBlock::deferred(move || {
            Self::render_conversation_text(&theme, &markers.response, &text, osc8_links)
        })
    }

    /// Use the same styling for assistant replies and eager user-tool prose.
    pub(super) fn render_conversation_text(
        theme: &tau_themes::Theme,
        prefix: &str,
        text: &str,
        osc8_links: bool,
    ) -> tau_cli_term::StyledBlock {
        markdown_prefixed_block_with_osc8(
            theme,
            tau_themes::names::AGENT_RESPONSE,
            prefix,
            text,
            osc8_links,
        )
    }

    fn record_finished_assistant_context(
        &mut self,
        editor_response: Option<(String, Option<String>)>,
    ) {
        let Some((retained, published)) = editor_response else {
            return;
        };
        self.transcript
            .runtime
            .editor_conversation_context
            .last_response = Some(retained);
        self.transcript
            .runtime
            .editor_conversation_context
            .current_response = None;
        if let Some(published) = published
            && let Ok(mut context) = self.editor.editor_context.lock()
        {
            context.last_response = Some(published);
            context.current_response = None;
        }
    }

    fn record_finished_turn_stats(
        &mut self,
        staged: Option<(TurnStatsPresentationProjection, tau_cli_term::StyledBlock)>,
        cache_estimate_context: Option<CacheEstimateContext>,
    ) {
        let Some((projection, block)) = staged else {
            self.transcript.history.turn_stats_predecessor = None;
            return;
        };
        let total = &mut self.transcript.status.cumulative_agent_token_usage;
        total.sent_tokens = total
            .sent_tokens
            .saturating_add(projection.usage.prompt_sent_tokens);
        total.cached_tokens = total
            .cached_tokens
            .saturating_add(projection.usage.prompt_cached_tokens);
        total.received_tokens = total
            .received_tokens
            .saturating_add(projection.usage.response_received_tokens);
        let bid = self.resources.handle.print_output("turn-stats", block);
        let usage = projection.usage;
        self.transcript.history.turn_stats_predecessor =
            Some(TurnStatsPredecessor::new(usage, cache_estimate_context));
        self.transcript
            .history
            .turn_stats_history
            .push(TurnStatsBlockEntry {
                block_id: bid,
                projection,
            });
    }

    /// Adds a durable terminal response's token delta to one UI-owned total.
    pub(super) fn add_finished_token_usage(
        total: &mut tau_proto::TokenUsageCounts,
        usage: &tau_proto::ProviderTokenUsage,
    ) {
        total.sent_tokens = total.sent_tokens.saturating_add(usage.prompt_sent_tokens);
        total.cached_tokens = total
            .cached_tokens
            .saturating_add(usage.prompt_cached_tokens);
        total.received_tokens = total
            .received_tokens
            .saturating_add(usage.response_received_tokens);
    }

    fn render_user_provider_response_items(
        &mut self,
        finished: &tau_proto::ProviderResponseFinished,
        projection: FinishedResponseProjection,
        outer_turn: Option<tau_proto::AgentOuterTurnId>,
    ) {
        // The event has already been routed into the owning agent transcript.
        // Only the main agent's tool calls land in the UI as their own blocks.
        // Sub-agent activity is summarized through generic watched-agent stats,
        // so the user sees one activity line per watched agent rather than a
        // flood of nested invocations.
        if finished.output_items.is_empty() {
            self.finish_prompt_tool_summary();
            if let Some(block) = projection.placeholder {
                self.render_provider_response_placeholder(block);
            }
            return;
        }
        let tool_call_count = projection.admitted_tool_calls;
        let has_declared_tool_call = projection.declared_tool_calls != 0;
        self.transcript.status.main_agent_turn_active =
            has_declared_tool_call || !self.transcript.status.main_backgrounded_tools.is_empty();
        self.transcript.status.main_tools_total += tool_call_count as u64;
        self.transcript.status.main_tools_visible = tool_call_count != 0;
        // A full-only batch keeps an existing prompt summary open.
        let summary_block_id = if projection.summarized_tool_calls != 0 || tool_call_count == 0 {
            self.prepare_tool_summary_for_finished_calls(projection.summarized_tool_calls)
        } else {
            None
        };
        let owner = CodemodeToolOwner::provider(
            finished.agent_prompt_id.clone(),
            outer_turn,
            self.transcript.status.codemode_prompt_group,
        );
        for item in projection.items {
            self.render_finished_context_item(item, summary_block_id, &owner);
        }
        if let Some(block) = projection.placeholder {
            self.render_provider_response_placeholder(block);
        }
        self.resources.handle.redraw();
    }

    fn render_provider_response_placeholder(&mut self, block: tau_cli_term::StyledBlock) {
        self.resources
            .handle
            .print_output("agent-response-placeholder", block);
    }

    /// Classifies and renders durable provider items outside the publication
    /// cut.
    fn stage_finished_context_items(
        &mut self,
        finished: &tau_proto::ProviderResponseFinished,
        terminal_tool_calls: &TerminalToolCalls,
    ) -> Vec<FinishedContextProjection> {
        let mut projected_calls = terminal_tool_calls.iter();
        let mut displays = finished.full_tool_call_displays.iter().peekable();
        #[cfg(test)]
        let mut message_materializations = 0;
        #[cfg(test)]
        let mut message_concat_allocations = 0;
        let items = finished
            .output_items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| match item {
                ContextItem::Message(message) => assistant_text_with_citations(
                    message,
                    &finished.accepted_trailer_text[finished
                        .accepted_trailer_text
                        .partition_point(|cut| cut.item < index)
                        ..finished
                            .accepted_trailer_text
                            .partition_point(|cut| cut.item <= index)],
                    #[cfg(test)]
                    &mut message_concat_allocations,
                )
                .map(|text| {
                    #[cfg(test)]
                    {
                        message_materializations += 1;
                    }
                    FinishedContextProjection::Message(self.finished_message_block(text))
                }),
                ContextItem::ToolCall(item) => {
                    let call = projected_calls
                        .next()
                        .expect("terminal projection preserves tool-call order");
                    while displays
                        .peek()
                        .is_some_and(|display| (display.item_index as usize) < index)
                    {
                        displays.next();
                    }
                    let invocation_display = displays
                        .next_if(|display| display.item_index as usize == index)
                        .map(|display| {
                            Box::new(invocation_tool_use_state(display, &item.arguments))
                        });
                    Some(FinishedContextProjection::ToolCall {
                        call_id: call.call_id.clone(),
                        name: call.name.clone(),
                        admitted: call.admitted,
                        invocation_display,
                    })
                }
                ContextItem::Compaction(_) => Some(FinishedContextProjection::Compaction(
                    render_compaction_block(
                        &self.resources.theme,
                        Self::compaction_success_status(finished.compaction_original_input_tokens),
                        CompactionStatus::Success(None),
                    ),
                )),
                _ => None,
            })
            .collect();
        #[cfg(test)]
        {
            self.editor
                .final_semantic_projection
                .message_materializations += message_materializations;
            self.editor
                .final_semantic_projection
                .message_concat_allocations += message_concat_allocations;
        }
        let projected_calls_exhausted = projected_calls.next().is_none();
        // ast-grep-ignore: debug-assert-expression-must-not-mutate
        debug_assert!(projected_calls_exhausted);
        items
    }

    /// Renders an error or output-length terminal placeholder.
    fn stage_finished_placeholder(
        &self,
        finished: &tau_proto::ProviderResponseFinished,
        terminal_tool_calls: &TerminalToolCalls,
    ) -> Option<tau_cli_term::StyledBlock> {
        use tau_themes::names;

        let reasoning_length = crate::output_length::chat_reasoning_length_message(finished);
        let text = if let Some(error) = finished.error.as_deref().or(reasoning_length.as_deref()) {
            error
        } else if finished.stop_reason == tau_proto::ProviderStopReason::Length
            && finished.output_items.is_empty()
        {
            "Output-token limit reached. No output was produced; check the request and server generation limits."
        } else if finished.output_items.is_empty() {
            finished.error.as_deref()?
        } else if finished.stop_reason != tau_proto::ProviderStopReason::Length {
            return None;
        } else if matches!(
            finished.output_length_disposition,
            tau_proto::OutputLengthDisposition::ContinuationPlanned { .. }
        ) {
            "Output limit reached; continuing once from retained reasoning."
        } else if !terminal_tool_calls.is_empty() {
            "Model reached its output-token limit while producing a tool call. The incomplete call was not executed."
        } else if finished
            .output_items
            .iter()
            .any(|item| matches!(item, ContextItem::Message(_)))
        {
            "Model reached its output-token limit before completing the turn. The displayed response may be incomplete."
        } else {
            "Model reached its output-token limit before completing the turn. No assistant answer or executable tool call was produced."
        };
        Some(markdown_prefixed_block_with_osc8(
            &self.resources.theme,
            names::AGENT_RESPONSE,
            &format!(
                "{}@{}: ",
                self.resources.markers.response, finished.agent_id
            ),
            text,
            self.presentation.osc8_links,
        ))
    }

    fn prepare_tool_summary_for_finished_calls(
        &mut self,
        tool_call_count: usize,
    ) -> Option<tau_cli_term::BlockId> {
        if tool_call_count == 0 {
            self.finish_prompt_tool_summary();
            return None;
        }
        if matches!(
            self.presentation.show_tools,
            tau_config::settings::ShowTools::SummarizePrompt
        ) {
            return Some(self.create_or_update_prompt_tool_summary(tool_call_count as u64));
        }
        Some(self.create_turn_tool_summary(tool_call_count as u64))
    }

    fn create_or_update_prompt_tool_summary(&mut self, total_delta: u64) -> tau_cli_term::BlockId {
        if let Some(id) = self.transcript.status.prompt_tool_summary {
            if let Some(summary) = self.transcript.status.tool_summaries.get_mut(&id) {
                summary.total += total_delta;
            }
            if self.transcript.status.prompt_tool_summary_active {
                self.update_tool_summary_block(id);
                return id;
            }
            if let Some(summary) = self.transcript.status.tool_summaries.remove(&id) {
                return self.create_prompt_tool_summary(summary);
            }
        }
        let summary = ToolSummaryDisplay {
            total: total_delta,
            ..ToolSummaryDisplay::default()
        };
        self.create_prompt_tool_summary(summary)
    }

    fn create_prompt_tool_summary(&mut self, summary: ToolSummaryDisplay) -> tau_cli_term::BlockId {
        let block = self.render_summary_block(&summary);
        let id = self
            .resources
            .handle
            .new_block("tool-summary:prompt", block);
        self.resources.handle.push_above_active(id);
        self.transcript.status.tool_summaries.insert(id, summary);
        self.transcript.status.prompt_tool_summary = Some(id);
        self.transcript.status.prompt_tool_summary_active = true;
        id
    }

    pub(super) fn finish_prompt_tool_summary(&mut self) {
        self.transcript.status.codemode_prompt_group += 1;
        let Some(block_id) = self.transcript.status.prompt_tool_summary.take() else {
            self.transcript.status.prompt_tool_summary_active = false;
            return;
        };
        self.transcript.status.prompt_tool_summary_active = false;
        let Some(summary) = self.transcript.status.tool_summaries.remove(&block_id) else {
            return;
        };
        self.resources.handle.remove_block(block_id);
        let new_block_id = self
            .resources
            .handle
            .print_output("tool-summary", self.render_summary_block(&summary));
        self.transcript
            .status
            .tool_summaries
            .insert(new_block_id, summary);
    }

    fn create_turn_tool_summary(&mut self, total: u64) -> tau_cli_term::BlockId {
        let summary = ToolSummaryDisplay {
            total,
            ..ToolSummaryDisplay::default()
        };
        let block = self.render_summary_block(&summary);
        let id = self.resources.handle.new_block("tool-summary:turn", block);
        self.resources.handle.push_above_active(id);
        self.transcript.status.tool_summaries.insert(id, summary);
        id
    }

    fn render_finished_context_item(
        &mut self,
        item: FinishedContextProjection,
        summary_block_id: Option<tau_cli_term::BlockId>,
        codemode_owner: &CodemodeToolOwner,
    ) {
        match item {
            FinishedContextProjection::Message(block) => {
                self.resources.handle.print_output("agent-response", block);
            }
            FinishedContextProjection::ToolCall {
                call_id,
                name,
                admitted: true,
                invocation_display,
            } => {
                let summary_block_id = if invocation_display.is_some() {
                    None
                } else {
                    summary_block_id
                };
                self.render_tool_call_placeholder(
                    &call_id,
                    &name,
                    codemode_owner.clone(),
                    summary_block_id,
                    invocation_display,
                );
            }
            FinishedContextProjection::ToolCall {
                admitted: false, ..
            } => {}
            FinishedContextProjection::Compaction(block) => {
                self.resources
                    .handle
                    .print_output("compaction-completed", block);
            }
        }
    }

    fn render_tool_call_placeholder(
        &mut self,
        call_id: &tau_proto::ToolCallId,
        name: &tau_proto::ToolName,
        codemode_tool_owner: CodemodeToolOwner,
        summary_block_id: Option<tau_cli_term::BlockId>,
        invocation_display: Option<Box<tau_proto::ToolUseState>>,
    ) {
        self.transcript
            .history
            .codemode_tool_owners
            .insert(call_id.clone(), codemode_tool_owner);
        let mut live_display = None;
        if let Some(state) = self.transcript.runtime.tool_calls.get_mut(call_id) {
            let newly_qualified =
                invocation_display.is_some() && state.invocation_display.is_none();
            if newly_qualified {
                state.invocation_display = invocation_display;
            }
            if state.summary_block_id.is_none() {
                state.summary_block_id = summary_block_id;
            }
            if state.display_name.as_ref() != Some(name) || newly_qualified {
                state.display_name = Some(name.clone());
                if let (Some(block_id), Some(mut display)) =
                    (state.block_id, state.live_display.take())
                {
                    display.tool_name = name.to_string();
                    if newly_qualified {
                        Self::apply_invocation_display(&mut display, state);
                    }
                    live_display = Some((block_id, display.clone()));
                    state.live_display = Some(display);
                }
            }
            if let Some((block_id, display)) = live_display {
                let block = self.render_live_tool_block(&display);
                self.resources.handle.set_block(block_id, block);
            }
            return;
        }
        let history_id = self.resources.handle.new_block(
            format!("tool-call-history:{name}:{call_id}"),
            Self::empty_block(),
        );
        self.resources.handle.push_history(history_id);
        self.transcript.runtime.tool_calls.insert(
            call_id.clone(),
            ToolCallState {
                display_name: Some(name.clone()),
                invocation_display,
                history_block_id: Some(history_id),
                summary_block_id,
                ..ToolCallState::default()
            },
        );
    }
}

/// Read invocation text from the already-retained tool call arguments.
fn invocation_tool_use_state(
    display: &tau_proto::FullToolCallDisplay,
    arguments: &CborValue,
) -> tau_proto::ToolUseState {
    let text = if let Some(argument) = &display.text_argument {
        arguments.as_map().and_then(|fields| {
            fields
                .iter()
                .find(|(name, _)| name.as_text() == Some(argument.as_str()))
                .and_then(|(_, value)| value.as_text())
        })
    } else {
        arguments.as_text()
    };
    tau_proto::ToolUseState {
        args: display.label.clone(),
        stats: text
            .map(tau_proto::ToolUseStats::for_text)
            .unwrap_or_default(),
        payload: text.map(|text| tau_proto::ToolUsePayload::Text {
            text: text.to_owned(),
        }),
        ..Default::default()
    }
}

/// Resolves the event's durable recording time in the viewer's local timezone.
fn local_turn_time(recorded_at: UnixMicros) -> Option<(u8, u8)> {
    use jiff::tz::TimeZone;

    let micros = i64::try_from(recorded_at.get()).ok()?;
    let timestamp = jiff::Timestamp::from_microsecond(micros).ok()?;
    // Sandboxed installations may have no readable timezone database.
    let local = timestamp.to_zoned(TimeZone::try_system().unwrap_or(TimeZone::UTC));
    Some((
        local.hour().try_into().ok()?,
        local.minute().try_into().ok()?,
    ))
}

/// Qualifies a response on a known private route for a cache comparison.
fn cache_estimate_context(
    model: Option<&tau_proto::ModelId>,
    model_params: Option<tau_proto::ModelParams>,
    finished: &tau_proto::ProviderResponseFinished,
) -> Option<CacheEstimateContext> {
    use tau_proto::{ProviderBackendKind, ProviderBackendTransport};

    let model = model?;
    let model_params = model_params?;
    let backend = finished.backend.as_ref()?;
    if backend.kind != ProviderBackendKind::Responses
        || backend.base_url != "https://chatgpt.com/backend-api"
        || backend.transport != ProviderBackendTransport::Websocket
        || backend.stale_chain_fallback
        || finished.provider_attempt != tau_proto::ProviderAttempt::ONE
        || finished
            .ws_pool_delta
            .is_some_and(|delta| delta.upgrades != 0 || delta.silent_reconnects != 0)
    {
        return None;
    }
    // The cache allowance was assessed on these private model families. The
    // provider alias can be configured locally but must match across the pair.
    match model.model.as_str() {
        "gpt-6-astra" | "gpt-6.1-terra" | "gpt-6.2-astra" | "gpt-6.2-sol" => {
            Some(CacheEstimateContext::private(model.clone(), model_params))
        }
        _ => None,
    }
}

/// Project assistant text while turning validated semantic citation ranges into
/// ordinary Markdown links consumed by the existing OSC8-safe renderer.
pub(super) fn assistant_text_with_citations<'a>(
    message: &'a tau_proto::MessageItem,
    omissions: &[OmittedText],
    #[cfg(test)] allocations: &mut u64,
) -> Option<Cow<'a, str>> {
    let text = assistant_text_from_message_item(
        message,
        #[cfg(test)]
        allocations,
    )?;
    let mut invalid_metadata = message
        .content
        .iter()
        .any(|part| matches!(part, tau_proto::ContentPart::CitationMetadataInvalid));
    let mut citations = message
        .content
        .iter()
        .filter_map(|part| match part {
            tau_proto::ContentPart::UrlCitation { citation } => Some((
                citation.start() as usize,
                citation.end() as usize,
                citation.url(),
                citation.title(),
            )),
            _ => None,
        })
        .collect::<Vec<_>>();
    if citations.is_empty() && !invalid_metadata {
        return Some(text);
    }
    citations.sort_by_key(|(start, end, _, _)| (*start, *end));
    let chars = text.chars().collect::<Vec<_>>();
    let cuts = citation_scalar_cuts(message, omissions);
    let original_len = chars.len()
        + cuts
            .last()
            .map_or(0, |(original, retained)| original.end - retained);
    let mut valid_citations = Vec::new();
    for (start, end, url, title) in citations {
        if start >= end || end > original_len {
            invalid_metadata = true;
            continue;
        }
        let project = |index| {
            cuts.get(..cuts.partition_point(|(range, _)| range.start < index))
                .and_then(|prefix| prefix.last())
                .map_or(index, |(cut, retained)| {
                    retained + index.saturating_sub(cut.end)
                })
        };
        let (start, end) = (project(start), project(end));
        if start < end {
            valid_citations.push((start, end, url, title));
        }
    }
    let overlaps = valid_citations.windows(2).any(|pair| pair[1].0 < pair[0].1);
    if overlaps {
        let mut rendered = text.into_owned();
        rendered.push_str("\n\nSources:");
        for (start, end, url, title) in valid_citations {
            rendered.push_str("\n- [");
            let label = if title.is_empty() {
                chars[start..end].iter().collect::<String>()
            } else {
                title.to_owned()
            };
            push_markdown_link_label(&mut rendered, &label);
            rendered.push_str("](");
            push_markdown_link_destination(&mut rendered, url);
            rendered.push(')');
        }
        if invalid_metadata {
            rendered.push_str("\n\ncitation metadata invalid");
        }
        return Some(Cow::Owned(rendered));
    }

    let mut cursor = 0;
    let mut rendered = String::with_capacity(text.len().saturating_add(valid_citations.len() * 32));
    for (start, end, url, _title) in valid_citations {
        let span = &chars[start..end];
        if matches!(span.first(), Some('[' | '('))
            && is_markdown_link_to(&span.iter().collect::<String>(), url)
        {
            continue;
        }
        rendered.extend(&chars[cursor..start]);
        rendered.push('[');
        for character in span {
            if matches!(character, '\\' | '[' | ']') {
                rendered.push('\\');
            }
            rendered.push(*character);
        }
        rendered.push_str("](");
        push_markdown_link_destination(&mut rendered, url);
        rendered.push(')');
        cursor = end;
    }
    rendered.extend(&chars[cursor..]);
    if invalid_metadata {
        rendered.push_str("\n\ncitation metadata invalid");
    }
    Some(Cow::Owned(rendered))
}

/// Resolve original per-part byte cuts to message-wide scalar ranges and
/// their insertion points in the retained text. The terminal fact carries
/// cuts sorted by original offset; within a part, earlier cuts shift later
/// byte offsets into the retained text.
fn citation_scalar_cuts(
    message: &tau_proto::MessageItem,
    omissions: &[OmittedText],
) -> Vec<(Range<usize>, usize)> {
    if omissions.is_empty() {
        return Vec::new();
    }
    let mut cuts = Vec::with_capacity(omissions.len());
    let mut omissions = omissions.iter().peekable();
    let mut retained = 0;
    let mut removed_scalars = 0;
    for (index, part) in message.content.iter().enumerate() {
        let text = content_part_text(part);
        let mut cursor = 0;
        let mut removed_bytes = 0;
        while let Some(cut) = omissions.next_if(|cut| cut.part == index) {
            let Some(prefix) = cut
                .offset
                .checked_sub(removed_bytes)
                .and_then(|offset| text.get(cursor..offset))
            else {
                // Canonical terminal facts validate omissions before
                // publication. Do not trust a broken event to index the UI.
                return Vec::new();
            };
            retained += prefix.chars().count();
            cursor += prefix.len();
            let start = retained + removed_scalars;
            removed_scalars += cut.text.chars().count();
            removed_bytes += cut.text.len();
            cuts.push((start..retained + removed_scalars, retained));
        }
        retained += text[cursor..].chars().count();
    }
    cuts
}

fn push_markdown_link_label(output: &mut String, label: &str) {
    for character in label.chars() {
        if matches!(character, '\\' | '[' | ']') {
            output.push('\\');
        }
        output.push(character);
    }
}

fn push_markdown_link_destination(output: &mut String, url: &str) {
    // CommonMark angle destinations preserve URL semantics while containing
    // literal parentheses as syntax rather than rewriting reserved delimiters.
    output.push('<');
    output.push_str(url);
    output.push('>');
}
