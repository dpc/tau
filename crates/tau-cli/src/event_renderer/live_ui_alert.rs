use tau_harness::ui_alert::{UiAlert, UiAlertKind, cache_miss_id};

use super::EventRenderer;

impl EventRenderer {
    /// Render live operator alerts independently of the selected transcript.
    pub(crate) fn show_live_ui_alert(
        &mut self,
        local_session: &tau_proto::SessionId,
        alert: UiAlert,
    ) {
        let source = format!(
            "&{}/@{}",
            tau_proto::visible_escape_metadata(alert.session.as_str()),
            tau_proto::visible_escape_metadata(alert.agent.as_str())
        );
        let text = match alert.kind {
            // The source UI already receives the canonical event with the
            // reason.
            UiAlertKind::Attention if &alert.session == local_session => return,
            UiAlertKind::Attention => format!("{source} requests your attention."),
            UiAlertKind::CacheMiss {
                prompt,
                reusable,
                cached,
            } => format!(
                "{source}: severe cache miss; read {cached} of {reusable} estimated reusable tokens [{}].",
                cache_miss_id(&alert.session, &prompt)
            ),
        };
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
