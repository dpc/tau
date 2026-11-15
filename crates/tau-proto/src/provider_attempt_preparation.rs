//! Content-free admission before materializing a finite provider attempt.

use serde::{Deserialize, Serialize};

use crate::{AgentId, AgentPromptId, ModelId, PromptOperation, ProviderAttempt, SessionId};

/// Harness request to resolve credentials and obtain finite-attempt capacity.
///
/// Preparation performs no inference and consumes no retry budget. Providers
/// retain backend-local identity pins by episode; credentials and their hashes
/// never cross this interface.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProviderAttemptPreparation {
    /// Fresh process-local admission correlation, scoped to this connection.
    pub admission_id: String,
    /// Agent owning the logical work.
    pub agent_id: AgentId,
    /// Session owning cancellation and diagnostics.
    pub session_id: SessionId,
    /// Stable first-prompt identity of the logical episode.
    pub episode_id: AgentPromptId,
    /// Reserved identity of the attempt to materialize after admission.
    pub agent_prompt_id: AgentPromptId,
    /// Captured provider-qualified model.
    pub model: ModelId,
    /// Captured operation and paid-work policy.
    pub operation: PromptOperation,
    /// Harness-derived finite attempt ordinal; ordinary display may saturate.
    pub attempt: ProviderAttempt,
    /// Whether admission establishes, preserves, or explicitly refreshes pins.
    pub mode: ProviderAttemptPreparationMode,
}

/// Account-continuity policy for one content-free preparation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProviderAttemptPreparationMode {
    /// Establish pins for new work or authorized ordinary cold recovery.
    Initial,
    /// Preserve the exact failed attempt's account pins.
    Automatic {
        /// Failed attempt whose provider-local pins must still exist.
        previous_agent_prompt_id: AgentPromptId,
    },
    /// Explicit user probe uses the existing manual credential-refresh policy.
    Manual {
        /// Parked failed attempt atomically claimed by the harness.
        previous_agent_prompt_id: AgentPromptId,
    },
}
