//! Private account continuity across harness-owned retry attempts.

use super::*;

/// Pins retained without prompt context after a finite failed attempt.
pub(super) struct ProviderEpisodePins {
    /// Agent whose next execution or unload bounds retention.
    pub(super) agent_id: tau_proto::AgentId,
    /// Exact failed attempt authorized to hand off automatic continuity.
    pub(super) failed_attempt: tau_proto::AgentPromptId,
    /// ChatGPT account anchor, never serialized.
    pub(super) chatgpt: Option<ChatGptRetryIdentity>,
    /// Grok subject/client anchor, never serialized.
    pub(super) grok: Option<grok::RetryIdentity>,
}

impl ProviderEpisodePins {
    /// Allows bearer refresh but rejects an automatic account switch.
    pub(super) fn matches(&self, backend: &PromptBackend) -> bool {
        automatic_retry_identity_matches(self.chatgpt.as_ref(), backend)
            && self.grok.as_ref().is_none_or(|pin| pin.matches(backend))
    }
}
