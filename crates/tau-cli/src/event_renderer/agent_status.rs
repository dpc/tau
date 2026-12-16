//! Agent stats and work status projections across the terminal UI.

use super::*;

/// Returns the stable UI spelling for one self-reported watched-agent work
/// phase.
pub(super) fn watched_agent_work_status_symbol(
    status: Option<&tau_proto::AgentWatchWorkStatusNotification>,
) -> String {
    crate::list_agents::work_status_symbol(status.map(|status| status.work_status.phase()))
        .to_owned()
}

impl EventRenderer {
    /// Applies a complete stats snapshot and renders live work-status changes.
    pub(super) fn handle_agent_stats_updated(
        &mut self,
        updated: &tau_proto::AgentStatsUpdated,
        replay: bool,
    ) {
        if self
            .session
            .current_session_id
            .as_ref()
            .is_some_and(|session_id| session_id != &updated.session_id)
        {
            return;
        }
        self.observe_pane_stats(updated, replay);
        self.remember_agent(updated.agent_id.clone());
        if !replay {
            self.render_work_status_change(updated);
        }
        if let Ok(mut navigation) = self.discovery.agent_navigation.lock() {
            navigation.apply_stats(
                &updated.agent_id,
                updated.navigation_mode,
                updated.runtime_state,
            );
        }
        if let Ok(mut statuses) = self.discovery.agent_completion_statuses.lock() {
            statuses.insert(
                updated.agent_id.clone(),
                crate::list_agents::agent_completion_status(updated),
            );
        }
        let queue_changed = self
            .watches
            .agent_stats
            .get(&updated.agent_id)
            .and_then(|stats| stats.queued_context_items.as_ref())
            != updated.queued_context_items.as_ref();
        self.watches
            .agent_stats
            .insert(updated.agent_id.clone(), updated.clone());
        if queue_changed {
            self.refresh_queued_message_blocks();
        }
        self.watches.agent_estimated_api_costs.record(
            updated.agent_id.clone(),
            AgentCostSnapshot::new(
                updated.estimated_api_cost,
                updated.creator_subtree_estimated_api_cost,
            ),
        );
        self.render_model_status_if_present();
        if self.selection.current_agent_id.as_ref() == Some(&updated.agent_id) {
            self.refresh_prompt_placeholder();
            self.resources.handle.redraw();
        }
        self.refresh_watched_agent_blocks();
    }

    /// Appends a changed model-reported snapshot to the reporting agent's
    /// transcript. Replay supplies a baseline through the shared stats cache.
    fn render_work_status_change(&mut self, updated: &tau_proto::AgentStatsUpdated) {
        use tau_proto::AgentWorkStatusPhase;

        let status = &updated.work_status;
        let phase = match status.phase() {
            AgentWorkStatusPhase::Working => "working",
            AgentWorkStatusPhase::Waiting => "waiting",
            AgentWorkStatusPhase::Blocked => "blocked",
            AgentWorkStatusPhase::Done => "done",
            AgentWorkStatusPhase::Unreported | AgentWorkStatusPhase::Unknown => return,
        };
        let Some(title) = status.title() else { return };
        if self
            .watches
            .agent_stats
            .get(&updated.agent_id)
            .is_some_and(|previous| &previous.work_status == status)
        {
            return;
        }
        let details = format!("{phase} - {}", tau_proto::visible_escape_metadata(title));
        let block =
            crate::tool_render::render_pseudo_tool_block(&self.resources.theme, "status", &details);
        if self.selection.displayed_agent_id.as_ref() == Some(&updated.agent_id) {
            self.resources.handle.print_output("work-status", block);
        } else {
            self.selection
                .agents_ui_state
                .entry(updated.agent_id.clone())
                .or_default()
                .output
                .print_output("work-status", block);
        }
    }

    /// Returns the selected-agent work phase and escaped task title.
    pub(super) fn selected_agent_work_status(
        &self,
        agent_id: &tau_proto::AgentId,
    ) -> (&'static str, Option<String>) {
        let Some(status) = self
            .watches
            .agent_stats
            .get(agent_id)
            .map(|stats| &stats.work_status)
        else {
            return (crate::list_agents::work_status_symbol(None), None);
        };
        (
            crate::list_agents::work_status_symbol(Some(status.phase())),
            status.title().map(tau_proto::visible_escape_metadata),
        )
    }
}
