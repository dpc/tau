//! Transient queue annotations derived solely from harness scheduler snapshots.

#[cfg(test)]
#[path = "queued_context_tests.rs"]
mod tests;

use super::EventRenderer;
use super::renderer_state::TranscriptState;
use crate::message_fact_render::MessageFactHeading;

/// Width-independent content retained for a compact external notification.
pub(super) enum ExternalMessageHeading {
    /// Ordinary extension-origin or delegated prompt projection.
    Text(String),
    /// Canonical message metadata with independently fitting fields.
    Fact(MessageFactHeading),
}

/// An external message's two display projections retained for mode changes.
pub(super) struct ExternalMessageBlockEntry {
    /// Incoming identity and owning agent, absent for outgoing or legacy rows.
    pub(super) queue_owner: Option<(tau_proto::AgentId, tau_proto::QueuedContextItem)>,
    /// Position-stable block in its owning transcript.
    pub(super) block_id: tau_cli_term::BlockId,
    /// Escaped heading with optional copyable metadata, never message payload.
    pub(super) compact: ExternalMessageHeading,
    /// Original verbose projection, including the body.
    pub(super) verbose: String,
    /// Lower-priority metadata that yields to the compact heading.
    pub(super) compact_detail: Option<String>,
}

impl EventRenderer {
    /// Renders a committed message fact in the current containing view.
    pub(super) fn handle_message_fact_event(&mut self, event: &tau_proto::Event) -> bool {
        use crate::message_fact_render::{
            MessageFactTarget, MessageFactTargetContext, render, target_agent_id,
        };

        let implied = target_agent_id(event).is_some_and(|target| {
            matches!(target, MessageFactTarget::Valid(agent) if self.selection.displayed_agent_id.as_ref() == Some(&agent))
        });
        let target_context = if implied {
            MessageFactTargetContext::Implied
        } else {
            MessageFactTargetContext::Explicit
        };
        let Some((compact, verbose)) = render(event, target_context) else {
            return false;
        };
        let queue_owner = target_agent_id(event).and_then(|target| match target {
            MessageFactTarget::Valid(agent) => {
                tau_proto::QueuedContextItem::from_event(event).map(|item| (agent, item))
            }
            MessageFactTarget::Invalid => None,
        });
        self.print_external_message(
            "message-fact",
            ExternalMessageHeading::Fact(compact),
            verbose,
            None,
            queue_owner,
        );
        true
    }

    /// Retains both human projections without changing canonical message data.
    pub(super) fn print_external_message(
        &mut self,
        label: &str,
        compact: ExternalMessageHeading,
        verbose: String,
        compact_detail: Option<String>,
        queue_owner: Option<(tau_proto::AgentId, tau_proto::QueuedContextItem)>,
    ) {
        let block_id = self.resources.handle.print_output(
            label,
            self.external_message_block_with_detail(
                &compact,
                &verbose,
                compact_detail.as_deref(),
                queue_owner.as_ref(),
            ),
        );
        self.transcript
            .history
            .external_message_history
            .push(super::ExternalMessageBlockEntry {
                queue_owner,
                block_id,
                compact,
                verbose,
                compact_detail,
            });
    }

    /// Keeps ordinary compact messages on one adaptive row and verbose bodies
    /// unchanged.
    pub(super) fn external_message_block(
        &self,
        compact: &str,
        verbose: &str,
        queue_owner: Option<&(tau_proto::AgentId, tau_proto::QueuedContextItem)>,
    ) -> tau_cli_term::StyledBlock {
        self.external_message_block_with_detail(
            &ExternalMessageHeading::Text(compact.to_owned()),
            verbose,
            None,
            queue_owner,
        )
    }

    /// Lays out inline detail with lower priority and copyable metadata below
    /// the adaptive compact heading.
    pub(super) fn external_message_block_with_detail(
        &self,
        compact: &ExternalMessageHeading,
        verbose: &str,
        compact_detail: Option<&str>,
        queue_owner: Option<&(tau_proto::AgentId, tau_proto::QueuedContextItem)>,
    ) -> tau_cli_term::StyledBlock {
        use tau_cli_term::resolve::{resolve, themed_block};
        use tau_cli_term::{
            PriorityLine, PriorityLineAlignment, PriorityLinePriority, PriorityLineTruncation,
        };

        use super::prompt_projection::{append_queued_marker, queued_marker};

        let queued_marker = queue_owner
            .filter(|(agent, item)| self.context_item_is_queued(agent, item))
            .map(|_| queued_marker(&self.resources.theme, self.presentation.osc8_links));
        let (compact_heading, compact_body) = match compact {
            ExternalMessageHeading::Text(text) => text.split_once('\n').unwrap_or((text, "")),
            ExternalMessageHeading::Fact(_) => ("", ""),
        };
        let mut block = self.submitted_message_fact_block(if self.presentation.verbose_mode {
            verbose.to_owned()
        } else if let ExternalMessageHeading::Fact(heading) = compact {
            heading.text()
        } else {
            compact_heading.to_owned()
        });
        let mut line = PriorityLine::new();
        if !self.presentation.verbose_mode {
            match compact {
                ExternalMessageHeading::Text(_) => line.push_truncated(
                    PriorityLinePriority::new(1),
                    PriorityLineAlignment::Left,
                    block.content.clone(),
                    PriorityLineTruncation::new(1, usize::MAX),
                ),
                ExternalMessageHeading::Fact(heading) => {
                    let theme = &self.resources.theme;
                    let body = resolve(theme, tau_themes::names::SYSTEM_INFO);
                    let inherited =
                        |name| crate::tool_render::overlay_style(body, resolve(theme, name));
                    line = heading.layout_line(
                        tau_cli_term::Span::new(
                            self.resources.markers.message.as_str(),
                            inherited(tau_themes::names::PROMPT_MARKER_SUBMITTED),
                        ),
                        body,
                        inherited(tau_themes::names::MARKDOWN_CODE),
                        queued_marker.as_ref(),
                    );
                }
            }
        }
        if let Some(detail) = compact_detail {
            let detail = themed_block(
                &self.resources.theme,
                tau_themes::names::SYSTEM_INFO,
                detail,
            );
            line.push_truncated(
                PriorityLinePriority::new(2),
                PriorityLineAlignment::Left,
                detail.content,
                PriorityLineTruncation::new(1, usize::MAX),
            );
        }
        if let Some(marker) = queued_marker {
            append_queued_marker(&mut block.content, marker.clone());
            if matches!(compact, ExternalMessageHeading::Text(_)) {
                line.push_attached(
                    PriorityLinePriority::new(0),
                    PriorityLineAlignment::Left,
                    marker,
                );
            }
        }
        if self.presentation.verbose_mode {
            block
        } else {
            let block = block.priority_line(line);
            if compact_body.is_empty() {
                return block;
            }
            let body = themed_block(
                &self.resources.theme,
                tau_themes::names::SYSTEM_NOTIFICATION_PAYLOAD,
                compact_body,
            );
            block.priority_line_body(body.content)
        }
    }

    /// Tests current scheduler ownership without inferring it from prompt
    /// starts.
    pub(super) fn context_item_is_queued(
        &self,
        agent: &tau_proto::AgentId,
        item: &tau_proto::QueuedContextItem,
    ) -> bool {
        self.watches
            .agent_stats
            .get(agent)
            .and_then(|stats| stats.queued_context_items.as_ref())
            .is_some_and(|items| items.contains(item))
    }

    /// Reprojects queue annotations in visible and detached transcripts in
    /// place.
    pub(super) fn refresh_queued_message_blocks(&mut self) {
        for (id, block) in self.queued_message_blocks(&self.transcript) {
            self.resources.handle.set_block(id, block);
        }
        let agents = self
            .selection
            .agents_ui_state
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        // These pure render helpers use the containing view to shorten message
        // endpoints. Change only that projection context, never terminal output
        // selection or shared input/editor state.
        let visible = self.selection.displayed_agent_id.take();
        for agent in agents {
            self.selection.displayed_agent_id = Some(agent.clone());
            let blocks =
                self.queued_message_blocks(&self.selection.agents_ui_state[&agent].transcript);
            if let Some(state) = self.selection.agents_ui_state.get_mut(&agent) {
                for (id, block) in blocks {
                    state.output.set_block(id, block);
                }
            }
        }
        self.selection.displayed_agent_id = None;
        let blocks = self.queued_message_blocks(&self.selection.no_agent_ui_state.transcript);
        for (id, block) in blocks {
            self.selection.no_agent_ui_state.output.set_block(id, block);
        }
        self.selection.displayed_agent_id = visible;
    }

    /// Builds replacement blocks without changing transcript bodies or
    /// positions.
    fn queued_message_blocks(
        &self,
        transcript: &TranscriptState,
    ) -> Vec<(tau_cli_term::BlockId, tau_cli_term::StyledBlock)> {
        let mut blocks = transcript
            .history
            .external_message_history
            .iter()
            .filter(|entry| entry.queue_owner.is_some())
            .map(|entry| {
                (
                    entry.block_id,
                    self.external_message_block_with_detail(
                        &entry.compact,
                        &entry.verbose,
                        entry.compact_detail.as_deref(),
                        entry.queue_owner.as_ref(),
                    ),
                )
            })
            .collect::<Vec<_>>();
        blocks.extend(transcript.history.message_history.iter().map(|entry| {
            (
                entry.block_id,
                self.render_agent_message_block_with_local_names(
                    &entry.event,
                    entry.session_id == self.session.current_session_id,
                ),
            )
        }));
        blocks
    }
}
