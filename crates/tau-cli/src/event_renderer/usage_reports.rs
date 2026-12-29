//! Transcript output for local usage commands.

use tau_cli_term::resolve::{resolve, themed_block};
use tau_proto::UnixMillis;
use tau_themes::names;

use super::EventRenderer;
use crate::tool_render::{cumulative_token_text, overlay_style};

impl EventRenderer {
    /// Renders the session-wide total with the same styles as turn totals.
    pub(crate) fn session_token_stats_block(&self) -> tau_cli_term::StyledBlock {
        let theme = &self.resources.theme;
        let mut block = themed_block(
            theme,
            names::SYSTEM_INFO,
            format!("{}session token totals: ", self.resources.markers.notice),
        );
        let notice_style = resolve(theme, names::SYSTEM_INFO);
        let metrics = cumulative_token_text(theme, self.session.session_token_usage);
        for span in metrics.spans() {
            let mut span = span.clone();
            span.style = overlay_style(notice_style, span.style);
            block.content.push(span);
        }
        block
    }

    /// Prints the flat session-wide provider token total.
    pub(crate) fn show_session_token_stats(&mut self) {
        self.resources
            .handle
            .print_output("session-stats", self.session_token_stats_block());
    }

    /// Prints the last reported quota windows across all providers in this
    /// harness.
    pub(crate) fn show_provider_usage(&mut self, now: UnixMillis) {
        self.print_usage_report("provider-usage", &self.role.quota_pacing.usage_report(now));
    }

    fn print_usage_report(&self, debug_id: &str, report: &str) {
        self.resources.handle.print_output(
            debug_id,
            themed_block(
                &self.resources.theme,
                names::SYSTEM_INFO,
                format!("{}{report}", self.resources.markers.notice),
            ),
        );
    }
}
