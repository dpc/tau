//! Transcript output for local usage commands.

use tau_cli_term::resolve::themed_block;
use tau_proto::UnixMillis;
use tau_themes::names;

use super::EventRenderer;
use crate::tool_render::format_token_count;
use crate::transcript_markers::NOTICE;

impl EventRenderer {
    /// Returns the flat token total exposed by `:session-stats`.
    pub(crate) fn session_token_stats_text(&self) -> String {
        let usage = &self.session.session_token_usage;
        format!(
            "session token totals: ↑{}/{} ↓{}",
            format_token_count(usage.cached_tokens),
            format_token_count(usage.sent_tokens),
            format_token_count(usage.received_tokens),
        )
    }

    /// Prints the flat session-wide provider token total.
    pub(crate) fn show_session_token_stats(&mut self) {
        self.print_usage_report("session-stats", &self.session_token_stats_text());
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
                format!("{NOTICE}{report}"),
            ),
        );
    }
}
