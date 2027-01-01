//! Durable retry ownership, separate from provider failure classification.

use serde::{Deserialize, Serialize};

use crate::{AgentPromptId, ProviderRetryCategory};

/// Harness-selected successor of one unsuccessful finite provider attempt.
///
/// The successor owns no materialized request yet. Ordinary inference selects
/// its current eligible branch when dispatching; standalone compaction retains
/// the transaction's fixed cut. A failed publication retries this exact plan,
/// never the provider attempt.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProviderRetryPlan {
    /// First prompt in the logical episode, also the deterministic jitter seed.
    pub episode_id: AgentPromptId,
    /// Pre-minted, single-use identity of the successor attempt.
    pub successor_agent_prompt_id: AgentPromptId,
    /// Number of failed finite attempts in this episode, including this
    /// failure.
    pub failed_attempts: u64,
    /// Previous Fibonacci interval, in milliseconds.
    pub previous_delay_millis: u64,
    /// Current Fibonacci interval, in milliseconds.
    pub current_delay_millis: u64,
    /// Closed classification selected from the admitted failure observation.
    pub category: ProviderRetryCategory,
    /// Refines `Unknown` when the model stopped inside its thinking block.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub incomplete_thinking: bool,
    /// Chosen independent delay, excluding a mutable shared-profile cooldown.
    pub delay_millis: u64,
    /// Wall-clock deadline in milliseconds since the Unix epoch.
    ///
    /// Restoring ordinary inference bounds the remaining wait by `delay_millis`
    /// so a backwards wall-clock adjustment cannot create an unbounded wait.
    /// This value never authorizes cold replay of standalone paid work.
    pub not_before_unix_millis: u64,
}
