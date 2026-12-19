//! Project canonical live events to the same user's operator UIs.

use super::*;
use crate::ui_alert::{UiAlert, UiAlertKind, UiAlertPublisher, cache_miss_id};

impl Harness {
    /// Project only the committed canonical event, never its report or replay.
    pub(super) fn observe_live_ui_alert(&mut self, event: &Event) {
        let session = &self.session_runtime.current_session_id;
        let (agent, kind) = match event {
            Event::AgentAttentionRequested(request) => {
                (request.agent_id.clone(), UiAlertKind::Attention)
            }
            Event::AgentUserInteractionRecorded(input) if self.runtime_io.ui_alerts.is_some() => {
                (input.agent_id.clone(), UiAlertKind::AttentionCleared)
            }
            Event::SessionAgentUnloaded(e)
                if &e.session_id == session && self.runtime_io.ui_alerts.is_some() =>
            {
                (e.agent_id.clone(), UiAlertKind::AttentionCleared)
            }
            Event::AgentRuntimeUnavailable(e)
                if &e.session_id == session && self.runtime_io.ui_alerts.is_some() =>
            {
                (e.agent_id.clone(), UiAlertKind::AttentionCleared)
            }
            Event::ProviderCacheMissDiagnostic(diagnostic)
                if UiAlertKind::severe_miss(
                    diagnostic.cacheable_input_tokens,
                    diagnostic.cached_tokens,
                ) =>
            {
                let Some(source) = self
                    .agent_id_for_prompt(&diagnostic.agent_prompt_id)
                    .and_then(|cid| self.agent_runtime.agent_registry.agents.get(&cid))
                else {
                    return;
                };
                let Some(agent) = &source.identity.agent_id else {
                    return;
                };
                let prompt = &diagnostic.agent_prompt_id;
                let reusable = diagnostic.cacheable_input_tokens;
                let cached = diagnostic.cached_tokens;
                // Preserve ephemeral traffic suppression. For durable work,
                // record every severe miss, including repeats hidden in the UI.
                if self.session_runtime.storage_mode.is_durable() && !self.agent_is_ephemeral(agent)
                {
                    tracing::warn!(incident = %cache_miss_id(session, prompt), %agent, %prompt, model = %diagnostic.model,
                        previous_input = diagnostic.previous_input_tokens, input = diagnostic.input_tokens,
                        reusable, cached, "severe_cache_miss");
                }
                if source
                    .dispatch
                    .last_provider_dispatch
                    .as_ref()
                    .is_some_and(|dispatch| dispatch.followed_idle_gap(prompt))
                {
                    return;
                }
                (
                    agent.clone(),
                    UiAlertKind::CacheMiss {
                        prompt: prompt.clone(),
                        reusable,
                        cached,
                    },
                )
            }
            _ => return,
        };
        if !self.session_runtime.exact_socket_session_required {
            return;
        }
        if self.runtime_io.ui_alerts.is_none() {
            self.runtime_io.ui_alerts =
                UiAlertPublisher::spawn(crate::runtime_dir::ui_alerts_dir()).ok();
        }
        if let Some(publisher) = &mut self.runtime_io.ui_alerts {
            publisher.publish(
                UiAlert {
                    session: session.clone(),
                    agent,
                    kind,
                },
                Instant::now(),
            );
        }
    }
}
