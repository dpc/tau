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
    pub(super) fn retire_interrupted_codemode_summaries(&mut self) {
        for summary in self.transcript.history.codemode_summary_stats.values_mut() {
            summary.stats.total = summary.stats.completed;
        }
        self.rerender_codemode_summaries();
    }

    /// Repaint the selected scope after a visibility change.
    pub(super) fn rerender_codemode_summaries(&self) {
        for &block_id in self.transcript.history.codemode_summary_stats.keys() {
            self.update_codemode_summary(block_id);
        }
    }

    fn update_codemode_summary(&self, block_id: BlockId) {
        let visibility = self.tool_visibility(true);
        let block = if self.presentation.verbose_mode
            && let Some(summary) = self
                .transcript
                .history
                .codemode_summary_stats
                .get(&block_id)
            && visibility == summary.mode
            && summary.stats.total != 0
        {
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
        self.resources.handle.set_block(block_id, block);
    }
}
