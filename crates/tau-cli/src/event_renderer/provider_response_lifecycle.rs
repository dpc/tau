//! Provider attempt lifecycle dispatch and failed-attempt presentation cleanup.

use super::*;

impl EventRenderer {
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
                    .prompts
                    .entry(failed.agent_prompt_id.clone())
                    .or_default()
                    .retry_successor = Some(failed.retry.successor_agent_prompt_id.clone());
                true
            }
            Event::ProviderPromptSubmitted(submitted) => {
                self.handle_provider_prompt_submitted(submitted);
                true
            }
            Event::ProviderResponseUpdated(update) => {
                self.handle_provider_response_updated(update);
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
