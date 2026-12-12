use tau_harness::ui_alert::{UiAlert, UiAlertKind, cache_miss_id};
use tau_proto::{AgentAttentionRequested, AgentId, SessionId, visible_escape_metadata};

use super::{COMPLETED_AGENT_RESPONSE_PREFIX, EventRenderer};

impl EventRenderer {
    /// Show the question only in the requesting agent's visible transcript.
    pub(super) fn show_local_attention_request(&mut self, request: &AgentAttentionRequested) {
        if self.selection.displayed_agent_id.as_ref() != Some(&request.agent_id) {
            self.show_attention_notice(&request.session_id, &request.agent_id);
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
        match alert.kind {
            // The canonical event already handles both local views.
            UiAlertKind::Attention if &alert.session == local_session => {}
            UiAlertKind::Attention => self.show_attention_notice(&alert.session, &alert.agent),
            UiAlertKind::CacheMiss { prompt, .. } => {
                self.show_operator_alert(format!(
                    "severe cache miss: {}",
                    cache_miss_id(&alert.session, &prompt)
                ));
            }
        }
    }

    /// Use the same content-free notice in all other agent and session views.
    fn show_attention_notice(&mut self, session: &SessionId, agent: &AgentId) {
        self.show_operator_alert(format!(
            "{}/{} requests your attention",
            visible_escape_metadata(session.as_str()),
            visible_escape_metadata(agent.as_str())
        ));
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
