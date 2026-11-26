//! Minimal retained presentation state for completed-turn statistics.

use std::time::Duration;

/// Request scope on a measured route eligible for the UI cache estimate.
pub(crate) struct CacheEstimateContext {
    /// Provider alias and model from the frozen request.
    model: tau_proto::ModelId,
    /// Controls used to send the request.
    params: tau_proto::ModelParams,
}

impl CacheEstimateContext {
    /// Captures the model and controls for one qualified response.
    pub(crate) fn private(model: tau_proto::ModelId, params: tau_proto::ModelParams) -> Self {
        Self { model, params }
    }

    fn continues(&self, previous: &Self) -> bool {
        self.model == previous.model
            // Requested effort can differ while lowering to the same control.
            && self.params.effort.effective == previous.params.effort.effective
            && self.params.verbosity == previous.params.verbosity
            && self.params.thinking_summary == previous.params.thinking_summary
            && self.params.service_tier == previous.params.service_tier
    }
}

/// Evidence for the denominator shown alongside a cache read count.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CacheReadOpportunity {
    /// The producer supplied an exact cache-read ceiling.
    Exact(u64),
    /// Adjacent comparable requests give a best-effort read baseline.
    Estimated(u64),
    /// No comparison is available; display the read count alone.
    Unknown,
}

/// Scalar usage values needed to present one completed provider response.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TurnStatsUsageProjection {
    /// Input tokens sent for this response.
    pub(crate) prompt_sent_tokens: u64,
    /// Input tokens served from the provider cache.
    pub(crate) prompt_cached_tokens: u64,
    /// Exact, estimated, or unavailable cache comparison.
    pub(crate) cache_read_opportunity: CacheReadOpportunity,
    /// Output tokens received for this response.
    pub(crate) response_received_tokens: u64,
}

impl From<&tau_proto::ProviderTokenUsage> for TurnStatsUsageProjection {
    fn from(usage: &tau_proto::ProviderTokenUsage) -> Self {
        Self {
            prompt_sent_tokens: usage.prompt_sent_tokens,
            prompt_cached_tokens: usage.prompt_cached_tokens,
            cache_read_opportunity: usage
                .prompt_cache_read_ceiling_tokens
                .map_or(CacheReadOpportunity::Unknown, CacheReadOpportunity::Exact),
            response_received_tokens: usage.response_received_tokens,
        }
    }
}

/// Per-agent response history used only to project the next turn's stats.
pub(crate) struct TurnStatsPredecessor {
    /// Input tokens sent for the preceding response.
    prompt_sent_tokens: u64,
    /// Output tokens received for the preceding response.
    response_received_tokens: u64,
    /// Route/model context, absent after a non-comparable response.
    cache_estimate_context: Option<CacheEstimateContext>,
}

impl TurnStatsPredecessor {
    /// Retains the usage and comparison scope of the newest response.
    pub(crate) fn new(
        usage: TurnStatsUsageProjection,
        cache_estimate_context: Option<CacheEstimateContext>,
    ) -> Self {
        Self {
            prompt_sent_tokens: usage.prompt_sent_tokens,
            response_received_tokens: usage.response_received_tokens,
            cache_estimate_context: cache_estimate_context
                .filter(|_| usage.prompt_cached_tokens <= usage.prompt_sent_tokens),
        }
    }
}

impl TurnStatsUsageProjection {
    /// Adds a best-effort baseline only when comparable input was observed.
    pub(crate) fn with_cache_baseline(
        mut self,
        previous: Option<&TurnStatsPredecessor>,
        context: Option<&CacheEstimateContext>,
    ) -> Self {
        if self.cache_read_opportunity == CacheReadOpportunity::Unknown
            && let Some(previous) = previous
            && let Some((context, previous_context)) =
                context.zip(previous.cache_estimate_context.as_ref())
            && context.continues(previous_context)
        {
            // Including prior output makes long responses look like cache
            // losses.
            let expected = self.prompt_sent_tokens.min(previous.prompt_sent_tokens);
            if expected != 0 {
                self.cache_read_opportunity = CacheReadOpportunity::Estimated(expected);
            }
        }
        self
    }

    /// Estimates input growth independently of the cache read baseline.
    pub(crate) fn new_prompt_tokens(self, previous: Option<&TurnStatsPredecessor>) -> u64 {
        self.prompt_sent_tokens
            .saturating_sub(previous.map_or(0, |previous| {
                previous
                    .prompt_sent_tokens
                    .saturating_add(previous.response_received_tokens)
            }))
    }
}

/// Per-agent cumulative values shown in a completed-turn statistics block.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct CumulativeTurnUsageProjection {
    /// Input tokens sent across completed responses.
    pub(crate) sent_tokens: u64,
    /// Input tokens served from cache across completed responses.
    pub(crate) cached_tokens: u64,
    /// Output tokens received across completed responses.
    pub(crate) received_tokens: u64,
}

impl From<tau_proto::TokenUsageCounts> for CumulativeTurnUsageProjection {
    fn from(usage: tau_proto::TokenUsageCounts) -> Self {
        Self {
            sent_tokens: usage.sent_tokens,
            cached_tokens: usage.cached_tokens,
            received_tokens: usage.received_tokens,
        }
    }
}

/// Complete allocation-free projection retained for one turn-stat block.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TurnStatsPresentationProjection {
    /// Local wall-clock hour and minute when the terminal was recorded.
    pub(crate) finished_local_time: Option<(u8, u8)>,
    /// Current response usage displayed by the block.
    pub(crate) usage: TurnStatsUsageProjection,
    /// Owning agent's cumulative usage after the response.
    pub(crate) cumulative_usage: CumulativeTurnUsageProjection,
    /// Input growth since the same agent's preceding response.
    pub(crate) new_prompt_tokens: u64,
    /// Latency of the current response.
    pub(crate) turn_latency: Option<Duration>,
    /// Owning agent's cumulative response latency.
    pub(crate) total_latency: Option<Duration>,
}
