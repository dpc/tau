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
        let symbols = &settings.symbols;
        Self {
            prompt: symbols.prompt_symbol.clone(),
            normal_prompt: symbols.normal_prompt_symbol.clone(),
            select_prompt: symbols.select_prompt_symbol.clone(),
            submitted_prompt: format!("{} ", symbols.submitted_prompt_symbol),
            streaming_response: format!("{} ", symbols.streaming_response_symbol),
            response: format!("{} ", symbols.response_symbol),
            thinking: format!("{} ", symbols.thinking_symbol),
            message: format!("{} ", symbols.message_symbol),
            status_update: format!("{} ", symbols.status_update_symbol),
            notice: format!("{} ", symbols.notice_symbol),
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
        let symbols = &mut settings.symbols;
        symbols.prompt_symbol = ">".into();
        symbols.submitted_prompt_symbol = ">".into();
        Self::from_settings(&settings)
    }
}
