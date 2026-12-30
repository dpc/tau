//! Independent summaries for the ordinary tool lifecycle nested inside exec.

use tau_cli_term::BlockId;
use tau_config::settings::ShowTools;

use super::*;

/// Identifies a summary at its native assistant-turn or user-prompt scope.
#[derive(Clone, Eq, Hash, PartialEq)]
pub(super) enum CodemodeSummaryGroup {
    /// Calls made by tools declared in one provider response.
    Turn(tau_proto::AgentPromptId),
    /// An invocation without a preceding provider declaration.
    UndeclaredTurn(tau_proto::ToolCallId),
    /// All calls made by tools declared across a submitted prompt.
    Prompt(tau_proto::AgentOuterTurnId),
    /// Presentation scope for old or incomplete events missing an outer-turn
    /// ID.
    UndeclaredPrompt(u64),
}

impl CodemodeSummaryGroup {
    fn mode(&self) -> ShowTools {
        match self {
            Self::Turn(_) | Self::UndeclaredTurn(_) => ShowTools::SummarizeTurn,
            Self::Prompt(_) | Self::UndeclaredPrompt(_) => ShowTools::SummarizePrompt,
        }
    }
}

/// Scope fixed by the parent at declaration/start, not by the time a child
/// finishes.
#[derive(Clone)]
pub(super) struct CodemodeToolOwner {
    /// The assistant tool-use turn.
    turn: CodemodeSummaryGroup,
    /// The enclosing submitted prompt.
    prompt: CodemodeSummaryGroup,
}

impl CodemodeToolOwner {
    /// Use the provider response to group sibling invocations in one turn.
    pub(super) fn provider(
        turn: tau_proto::AgentPromptId,
        outer_turn: Option<tau_proto::AgentOuterTurnId>,
        fallback: u64,
    ) -> Self {
        Self {
            turn: CodemodeSummaryGroup::Turn(turn),
            prompt: outer_turn.map_or(
                CodemodeSummaryGroup::UndeclaredPrompt(fallback),
                CodemodeSummaryGroup::Prompt,
            ),
        }
    }

    /// Use the parent call when there is no provider declaration to group by.
    pub(super) fn fallback(parent: tau_proto::ToolCallId, prompt: u64) -> Self {
        Self {
            turn: CodemodeSummaryGroup::UndeclaredTurn(parent),
            prompt: CodemodeSummaryGroup::UndeclaredPrompt(prompt),
        }
    }
}

/// Retained totals and the mode that reveals them.
pub(super) struct CodemodeSummary {
    /// Turn or prompt aggregation.
    mode: ShowTools,
    /// Started and completed child activity.
    stats: ToolSummaryDisplay,
}

impl EventRenderer {
    /// Count a child in both scopes so changing modes can repaint old calls.
    pub(super) fn count_codemode_tool_start(
        &mut self,
        parent: &tau_proto::ToolCallId,
    ) -> [BlockId; 2] {
        let owner = self
            .transcript
            .history
            .codemode_tool_owners
            .get(parent)
            .cloned()
            .unwrap_or_else(|| {
                CodemodeToolOwner::fallback(
                    parent.clone(),
                    self.transcript.status.codemode_prompt_group,
                )
            });

        [owner.turn, owner.prompt].map(|group| {
            let mode = group.mode();
            let block_id = *self
                .transcript
                .history
                .codemode_summaries
                .entry(group)
                .or_insert_with(|| {
                    let id = self
                        .resources
                        .handle
                        .new_block("codemode-tool-summary", Self::empty_block());
                    self.resources.handle.push_history(id);
                    id
                });
            self.transcript
                .history
                .codemode_summary_stats
                .entry(block_id)
                .or_insert_with(|| CodemodeSummary {
                    mode,
                    stats: ToolSummaryDisplay::default(),
                })
                .stats
                .total += 1;
            self.update_codemode_summary(block_id);
            block_id
        })
    }

    /// Recover child accounting from a terminal that arrived without a start.
    pub(super) fn codemode_terminal_summaries(
        &mut self,
        state: &ToolCallState,
        display: Option<&tau_proto::ToolUseState>,
    ) -> Option<[BlockId; 2]> {
        state.codemode_summary_blocks.or_else(|| {
            display?
                .parent_call_id
                .as_ref()
                .map(|parent| self.count_codemode_tool_start(parent))
        })
    }

    /// Fold a child's terminal event into both retained scopes.
    pub(super) fn record_codemode_summary_result(
        &mut self,
        blocks: Option<[BlockId; 2]>,
        display: Option<&tau_proto::ToolUseState>,
        diff: Option<&tau_proto::ToolUsePayload>,
        outcome: TerminalToolOutcome<'_>,
    ) {
        for block_id in blocks.into_iter().flatten() {
            if let Some(summary) = self
                .transcript
                .history
                .codemode_summary_stats
                .get_mut(&block_id)
            {
                Self::accumulate_tool_summary_result(&mut summary.stats, display, diff, outcome);
            }
            self.update_codemode_summary(block_id);
        }
    }

    /// Drop unfinished children when the connection closes, keeping completed
    /// stats.
    pub(super) fn retire_interrupted_codemode_summaries_everywhere(&mut self) {
        self.retire_interrupted_codemode_summaries();
        let detached = self
            .selection
            .agents_ui_state
            .iter()
            .filter(|(_, state)| {
                state
                    .transcript
                    .runtime
                    .tool_calls
                    .values()
                    .any(ToolCallState::is_nested)
            })
            .map(|(agent, _)| agent.clone())
            .collect::<Vec<_>>();
        for agent in detached {
            self.with_hidden_agent(agent, |this| {
                this.retire_interrupted_codemode_summaries();
                // Detached child rows cannot continue either. Retire them so
                // switching to full visibility cannot resurrect a live row.
                let handle = &this.resources.handle;
                this.transcript.runtime.tool_calls.retain(|_, state| {
                    if !state.is_nested() {
                        return true;
                    }
                    if let Some(block) = state.block_id {
                        handle.remove_block(block);
                    }
                    false
                });
            });
        }
    }

    fn retire_interrupted_codemode_summaries(&mut self) {
        let mut interrupted = Vec::new();
        for (&id, summary) in &mut self.transcript.history.codemode_summary_stats {
            if summary.stats.completed < summary.stats.total {
                summary.stats.total = summary.stats.completed;
                interrupted.push(id);
            }
        }
        for id in interrupted {
            self.update_codemode_summary(id);
        }
    }

    /// Repaint the selected scope after a visibility change.
    pub(super) fn rerender_codemode_summaries(&mut self) {
        let mut ids = self
            .transcript
            .history
            .codemode_summary_stats
            .keys()
            .copied()
            .collect::<Vec<_>>();
        ids.sort_unstable_by_key(|id| id.0);
        for block_id in ids {
            self.update_codemode_summary(block_id);
        }
    }

    /// Pending nested summaries take the place of their active child rows.
    pub(super) fn active_codemode_summary_ids(&self) -> impl Iterator<Item = BlockId> + '_ {
        self.transcript
            .runtime
            .active_codemode_summaries
            .values()
            .copied()
    }

    fn update_codemode_summary(&mut self, block_id: BlockId) {
        let visibility = self.tool_visibility(true);
        let Some(summary) = self
            .transcript
            .history
            .codemode_summary_stats
            .get(&block_id)
        else {
            return;
        };
        let visible = self.presentation.verbose_mode
            && visibility == summary.mode
            && summary.stats.total != 0;
        let block = if visible {
            let mut display = build_tool_summary_display(&summary.stats);
            display.tool_name = "codemode".to_owned();
            display.mark_nested(true);
            render_tool_block(
                &self.resources.theme,
                &display,
                self.presentation.osc8_links,
            )
        } else {
            Self::empty_block()
        };
        let handle = &self.resources.handle;
        if visible && summary.stats.completed < summary.stats.total {
            if let Some(active) = self
                .transcript
                .runtime
                .active_codemode_summaries
                .get(&block_id)
            {
                handle.set_block(*active, block);
            } else {
                // Keep an empty placeholder at the original history position
                // until the visible scope settles or the user changes modes.
                handle.set_block(block_id, Self::empty_block());
                let active = handle.new_block("codemode-tool-summary-active", block);
                handle.push_above_active_before_any(active, self.non_tool_activity_anchor_ids());
                self.transcript
                    .runtime
                    .active_codemode_summaries
                    .insert(block_id, active);
            }
        } else {
            if let Some(active) = self
                .transcript
                .runtime
                .active_codemode_summaries
                .remove(&block_id)
            {
                handle.remove_block(active);
            }
            handle.set_block(block_id, block);
        }
    }
}
