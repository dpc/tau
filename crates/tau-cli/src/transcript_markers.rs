//! User-configured leading symbols for the session's terminal presentation.

use tau_cli_term::TermHandle;
use tau_config::settings::CliSettings;

use crate::theme::active_prompt_marker;

/// Transcript prefixes and live editor prompt symbols for one UI.
pub(crate) struct TranscriptMarkers {
    /// Symbol for ordinary/Insert mode and queued prompts.
    pub(crate) prompt: String,
    /// Symbol for the live prompt in Helix Normal mode.
    normal_prompt: String,
    /// Symbol for the live prompt in Helix Select mode.
    select_prompt: String,
    /// Prefix for accepted human prompts.
    pub(crate) submitted_prompt: String,
    /// Prefix for streaming responses.
    pub(crate) streaming_response: String,
    /// Prefix for completed responses.
    pub(crate) response: String,
    /// Prefix for thinking blocks.
    pub(crate) thinking: String,
    /// Prefix for agent and external messages.
    pub(crate) message: String,
    /// Prefix for structured status updates.
    pub(crate) status_update: String,
    /// Prefix for UI and harness notices.
    pub(crate) notice: String,
}

impl TranscriptMarkers {
    /// Builds presentation prefixes, adding one space after each configured
    /// symbol.
    pub(crate) fn from_settings(settings: &CliSettings) -> Self {
        Self {
            prompt: settings.prompt_symbol.clone(),
            normal_prompt: settings.normal_prompt_symbol.clone(),
            select_prompt: settings.select_prompt_symbol.clone(),
            submitted_prompt: format!("{} ", settings.submitted_prompt_symbol),
            streaming_response: format!("{} ", settings.streaming_response_symbol),
            response: format!("{} ", settings.response_symbol),
            thinking: format!("{} ", settings.thinking_symbol),
            message: format!("{} ", settings.message_symbol),
            status_update: format!("{} ", settings.status_update_symbol),
            notice: format!("{} ", settings.notice_symbol),
        }
    }

    /// Updates the role-styled live prompt in all editing modes.
    pub(crate) fn apply_prompt(
        &self,
        handle: &TermHandle,
        theme: &tau_themes::Theme,
        role: Option<&str>,
    ) {
        handle.set_modal_left_prompts(
            active_prompt_marker(theme, &self.prompt, role),
            active_prompt_marker(theme, &self.normal_prompt, role),
            active_prompt_marker(theme, &self.select_prompt, role),
        );
    }

    /// Uses built-ins with the legacy terse human markers for existing tests.
    #[cfg(test)]
    pub(crate) fn test_default() -> Self {
        let mut settings = CliSettings::built_in();
        settings.prompt_symbol = ">".into();
        settings.submitted_prompt_symbol = ">".into();
        Self::from_settings(&settings)
    }
}
