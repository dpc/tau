//! Provider observation of one unsuccessful finite attempt.

use serde::{Deserialize, Serialize};

use crate::{
    AgentId, AgentPromptId, ProviderBackend, ProviderRetryCategory, ProviderTokenUsage, WsPoolDelta,
};

/// A finite attempt stopped and the provider considers another attempt safe.
///
/// This is an observation, not retry authority. The harness correlates the
/// exact admitted source, selects the operation's budget and schedule, and
/// publishes either a retry obligation or a terminal failure. Providers must
/// not report this after accepting semantic standalone-compaction output.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProviderAttemptFailedReport {
    /// Provider monotonic microseconds from first dispatch to first semantic
    /// output for this inference attempt, when observed. Accounting only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch_to_first_semantic_us: Option<u64>,
    /// Immutable materialized attempt that stopped.
    pub agent_prompt_id: AgentPromptId,
    /// Agent named by the submitted request; revalidated by the harness.
    pub agent_id: AgentId,
    /// Provider-local classification of the observed failure.
    pub category: ProviderRetryCategory,
    /// Refines `Unknown` when the model stopped inside its thinking block.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub incomplete_thinking: bool,
    /// Trusted backend timing hint relative to failure, when available.
    ///
    /// The harness decides which classes may use it; usage-window reset
    /// observations remain informational rather than scheduling authority.
    pub retry_after_millis: Option<u64>,
    /// Display-only provider detail, never assistant context.
    pub error: Option<String>,
    /// Response-local usage, absent when the backend supplied no accounting.
    pub usage: Option<ProviderTokenUsage>,
    /// Backend and transport that handled this attempt, when known.
    pub backend: Option<ProviderBackend>,
    /// Failed backend response identifier for accounting, never replay
    /// chaining.
    pub provider_response_id: Option<String>,
    /// Response-local WebSocket pool counters, when observed.
    pub ws_pool_delta: Option<WsPoolDelta>,
}
