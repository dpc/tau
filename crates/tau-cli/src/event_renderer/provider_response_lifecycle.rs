//! Provider attempt lifecycle dispatch and failed-attempt presentation cleanup.

use super::*;

fn provider_wait_needs_tick(state: &PromptState) -> bool {
    state.live_response_is_pending_indicator
        && state.provider_receipt.is_some()
        && state.provider_response_stats.is_none()
}

impl EventRenderer {
    /// Arms periodic elapsed-time repainting only for a visible unsampled turn.
    pub(super) fn sync_provider_wait_timer(&self) {
        if let Some(timer) = &self.activity.tool_timer {
            timer.set_provider_wait_active(
                self.transcript
                    .runtime
                    .prompts
                    .values()
                    .any(provider_wait_needs_tick),
            );
        }
    }

    /// Refreshes visible pending indicators without touching response text.
    /// A timer tick refreshes only elapsed-only markers, not provider samples.
    pub(super) fn repaint_provider_indicators(&self, only_waiting: bool) -> bool {
        use tau_themes::names;

        let mut changed = false;
        for state in self.transcript.runtime.prompts.values() {
            if state.live_response_is_pending_indicator
                && (!only_waiting || provider_wait_needs_tick(state))
                && let Some(block_id) = state.response_block_id
            {
                self.resources.handle.set_block(
                    block_id,
                    streaming_block_with_indicator_suffix(
                        &self.resources.theme,
                        names::AGENT_PENDING,
                        &self.resources.markers.streaming_response,
                        response_stats_indicator_for_prompt(state),
                    ),
                );
                changed = true;
            }
        }
        changed
    }

    fn handle_provider_prompt_submitted(
        &mut self,
        submitted: &tau_proto::ProviderPromptSubmitted,
        recorded_at: UnixMicros,
    ) {
        self.retire_retry_predecessors(&submitted.agent_prompt_id);
        let state = self
            .transcript
            .runtime
            .prompts
            .entry(submitted.agent_prompt_id.clone())
            .or_default();
        if state.provider_receipt.is_some() {
            return;
        }
        let now = Instant::now();
        state.started_at = Some(now);
        if state.is_standalone_compaction {
            return;
        }
        state.provider_receipt = Some((now, recorded_at));
        if state.response_block_id.is_none() {
            self.clear_accepted_submission_indicator();
            self.ensure_live_response_block_for_prompt(&submitted.agent_prompt_id);
        }
    }

    /// Dispatches provider lifecycle events into the owning transcript.
    pub(super) fn handle_provider_response_events(
        &mut self,
        prepared: &PreparedRendererEvent<'_>,
        recorded_at: UnixMicros,
    ) -> bool {
        let event = prepared.event();
        match event {
            Event::ProviderAttemptFailed(failed) => {
                self.transcript
                    .runtime
                    .codemode_outer_turns
                    .remove(&failed.agent_prompt_id);
                let state = self
                    .transcript
                    .runtime
                    .prompts
                    .entry(failed.agent_prompt_id.clone())
                    .or_default();
                state.retry_successor = Some(failed.retry.successor_agent_prompt_id.clone());
                let pending_response = if state.provider_receipt.is_some()
                    && state.live_response_is_pending_indicator
                    && let Some(block_id) = state.response_block_id.take()
                {
                    state.live_response_is_pending_indicator = false;
                    self.resources.handle.remove_block(block_id);
                    true
                } else {
                    false
                };
                let native_tools =
                    self.retire_provider_native_tools_for_prompt(&failed.agent_prompt_id);
                if pending_response || native_tools {
                    self.resources.handle.redraw();
                }
                true
            }
            Event::ProviderPromptSubmitted(submitted) => {
                self.handle_provider_prompt_submitted(submitted, recorded_at);
                true
            }
            Event::ProviderResponseUpdated(update) => {
                self.handle_provider_response_updated(update, recorded_at);
                true
            }
            Event::ProviderResponseFinished(finished) => {
                self.handle_provider_response_finished(
                    finished,
                    recorded_at,
                    prepared
                        .finished()
                        .expect("provider terminal preserves projection")
                        .1,
                );
                true
            }
            _ => false,
        }
    }

    /// Removes failed-attempt presentation only when its exact successor
    /// arrives. The backoff status stays visible while waiting; durable failure
    /// facts stay in the journal rather than becoming repeated assistant
    /// transcript output.
    pub(super) fn retire_retry_predecessors(&mut self, successor: &tau_proto::AgentPromptId) {
        let predecessors: Vec<_> = self
            .transcript
            .runtime
            .prompts
            .iter()
            .filter(|(_, state)| state.retry_successor.as_ref() == Some(successor))
            .map(|(id, _)| id.clone())
            .collect();
        for predecessor in predecessors {
            self.watches
                .finished_provider_prompts
                .insert(predecessor.clone());
            self.transcript
                .status
                .agent_activity
                .finish_prompt_if_active(&predecessor, &[]);
            self.mark_agent_prompt_inactive(&predecessor);
            self.retire_provider_native_tools_for_prompt(&predecessor);
            let state = self
                .transcript
                .runtime
                .prompts
                .remove(&predecessor)
                .expect("retry predecessor exists");
            for block in [
                state.thinking_block_id,
                state.response_block_id,
                state.compaction_block_id,
            ]
            .into_iter()
            .flatten()
            {
                self.resources.handle.remove_block(block);
            }
        }
    }
}
