//! Canonical failed-attempt boundary and its single successor obligation.

use serde::{Deserialize, Serialize};

use crate::{
    AgentId, AgentPromptId, ProviderBackend, ProviderRetryPlan, ProviderTokenUsage, WsPoolDelta,
};

/// Harness-owned completion of an unsuccessful attempt that will be replaced.
///
/// Unlike an accepted assistant response, this fact creates no assistant node.
/// It releases that attempt's deferred context inputs and atomically retains
/// the exact retry obligation. Known response-local usage remains accounting
/// evidence; absent accounting stays unknown.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProviderAttemptFailed {
    /// Provider monotonic microseconds from first dispatch to first semantic
    /// output for this inference attempt, when observed. Accounting only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch_to_first_semantic_us: Option<u64>,
    /// Agent owning the attempt and successor.
    pub agent_id: AgentId,
    /// Exact failed materialized attempt.
    pub agent_prompt_id: AgentPromptId,
    /// Harness-selected successor and independent backoff state.
    pub retry: ProviderRetryPlan,
    /// Display-only failure detail, never assistant context.
    pub error: Option<String>,
    /// Observed failed-attempt usage, not cumulative episode usage.
    pub usage: Option<ProviderTokenUsage>,
    /// Harness-captured effective price rates for this attempt.
    pub estimated_api_cost_rates: Option<crate::EstimatedApiCostRates>,
    /// Harness-derived cost for known response-local usage.
    pub estimated_api_cost_increment: Option<crate::EstimatedApiCost>,
    /// Observed backend and transport, when known.
    pub backend: Option<ProviderBackend>,
    /// Accounting-only response identifier, never provider replay authority.
    pub provider_response_id: Option<String>,
    /// Response-local WebSocket pool counters, when observed.
    pub ws_pool_delta: Option<WsPoolDelta>,
}
