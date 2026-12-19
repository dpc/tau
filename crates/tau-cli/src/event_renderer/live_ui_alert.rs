use std::time::Instant;

use tau_cli_term::BlockId;
use tau_harness::ui_alert::{FOREIGN_ATTENTION_TTL, UiAlert, UiAlertKind, cache_miss_id};
use tau_proto::{AgentAttentionRequested, AgentId, SessionId, visible_escape_metadata};

use super::{COMPLETED_AGENT_RESPONSE_PREFIX, EventRenderer};

/// An attachment-wide live row, never part of a saved transcript.
pub(super) struct Attention {
    /// Source session.
    session: SessionId,
    /// Public requesting agent.
    agent: AgentId,
    /// Only foreign sessions time out.
    deadline: Option<Instant>,
    /// Visible block, detached while swapping transcripts.
    row: Option<BlockId>,
}

impl EventRenderer {
    /// Show the question only in the requesting agent's visible transcript.
    pub(super) fn show_local_attention_request(&mut self, request: &AgentAttentionRequested) {
        if self
            .session
            .current_session_id
            .as_ref()
            .is_some_and(|id| id != &request.session_id)
        {
            return;
        }
        self.request_attention(&request.session_id, &request.agent_id, None);
        if self.selection.displayed_agent_id.as_ref() != Some(&request.agent_id) {
            return;
        }
        let block = self.marked_plain_block(
            tau_themes::names::SYSTEM_ATTENTION,
            COMPLETED_AGENT_RESPONSE_PREFIX,
            visible_escape_metadata(&request.reason),
        );
        self.resources
            .handle
            .print_output("request-attention", block);
    }

    /// Render live operator alerts independently of the selected transcript.
    pub(crate) fn show_live_ui_alert(&mut self, local_session: &SessionId, alert: UiAlert) {
        self.show_live_ui_alert_at(local_session, alert, Instant::now());
    }

    pub(super) fn show_live_ui_alert_at(
        &mut self,
        local_session: &SessionId,
        alert: UiAlert,
        now: Instant,
    ) {
        match alert.kind {
            // The canonical event already handles both local views.
            UiAlertKind::Attention | UiAlertKind::AttentionCleared
                if &alert.session == local_session => {}
            UiAlertKind::Attention => self.request_attention(
                &alert.session,
                &alert.agent,
                Some(now + FOREIGN_ATTENTION_TTL),
            ),
            UiAlertKind::AttentionCleared => self.clear_attention(&alert.session, &alert.agent),
            UiAlertKind::CacheMiss { prompt, .. } => {
                self.show_operator_alert(format!(
                    "severe cache miss: {}",
                    cache_miss_id(&alert.session, &prompt)
                ));
            }
        }
    }

    fn request_attention(
        &mut self,
        session: &SessionId,
        agent: &AgentId,
        deadline: Option<Instant>,
    ) {
        if let Some(entry) = self
            .attention
            .iter_mut()
            .find(|a| &a.session == session && &a.agent == agent)
        {
            entry.deadline = deadline;
            return;
        }
        self.attention.push(Attention {
            session: session.clone(),
            agent: agent.clone(),
            deadline,
            row: None,
        });
        self.show_attention();
        self.refresh_pane_status();
    }

    pub(super) fn has_local_attention(&self, agent: &AgentId) -> bool {
        self.attention.iter().any(|a| {
            Some(&a.session) == self.session.current_session_id.as_ref() && &a.agent == agent
        })
    }

    pub(super) fn clear_attention(&mut self, session: &SessionId, agent: &AgentId) {
        self.remove_attention(|a| &a.session == session && &a.agent == agent);
    }

    /// Age only foreign rows, even when the alert listener is unavailable.
    pub(crate) fn expire_attention(&mut self, now: Instant) {
        self.remove_attention(|a| a.deadline.is_some_and(|deadline| deadline <= now));
    }

    /// Let runtime retirement refresh the pane after forgetting the old phase.
    pub(super) fn remove_retired_attention(&mut self, event: &tau_proto::Event) -> bool {
        let (session, agent) = match event {
            tau_proto::Event::SessionAgentUnloaded(e) => (&e.session_id, &e.agent_id),
            tau_proto::Event::AgentRuntimeUnavailable(e) => (&e.session_id, &e.agent_id),
            _ => return false,
        };
        self.session.current_session_id.as_ref() == Some(session)
            && self.remove_attention_rows(|a| &a.session == session && &a.agent == agent)
    }

    fn remove_attention(&mut self, remove: impl Fn(&Attention) -> bool) {
        if self.remove_attention_rows(remove) {
            self.resources.handle.redraw();
            self.refresh_pane_status();
        }
    }

    fn remove_attention_rows(&mut self, remove: impl Fn(&Attention) -> bool) -> bool {
        let before = self.attention.len();
        self.attention.retain(|entry| {
            if !remove(entry) {
                return true;
            }
            if let Some(row) = entry.row {
                self.resources.handle.remove_block(row);
            }
            false
        });
        before != self.attention.len()
    }

    pub(super) fn hide_attention(&mut self) {
        for entry in &mut self.attention {
            if let Some(row) = entry.row.take() {
                self.resources.handle.remove_block(row);
            }
        }
    }

    pub(super) fn show_attention(&mut self) {
        let handle = &self.resources.handle;
        let mut changed = false;
        for i in 0..self.attention.len() {
            let entry = &self.attention[i];
            if entry.row.is_some() {
                continue;
            }
            let block = self.marked_plain_block(
                tau_themes::names::SYSTEM_ATTENTION,
                crate::transcript_markers::NOTICE,
                format!(
                    "{}/{} requests your attention",
                    visible_escape_metadata(entry.session.as_str()),
                    visible_escape_metadata(entry.agent.as_str())
                ),
            );
            let row = handle.new_block("attention", block);
            handle.push_above_active(row);
            self.attention[i].row = Some(row);
            changed = true;
        }
        if changed {
            handle.redraw();
        }
    }

    /// Retain a warning in the visible transcript even in compact mode.
    fn show_operator_alert(&mut self, text: String) {
        self.retain_harness_notice(
            "live-ui-alert",
            tau_proto::HarnessNotice::alert(
                tau_proto::notice_kind::HARNESS_NOTICE,
                text,
                tau_proto::NoticeLevel::Warning,
            ),
        );
    }
}
