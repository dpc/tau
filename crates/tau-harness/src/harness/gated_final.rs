//! Publication-local gated-final continuation state.

use std::collections::BTreeMap;

use tau_proto::{ConnectionId, ProviderResponseFinished};

/// Publication-local post-commit behavior for one gated final candidate.
#[derive(Clone)]
pub(crate) enum GatedFinalDisposition {
    /// Queue the next same-outer-turn reminder after the candidate commits.
    Challenge {
        /// Guidance to deliver only if the challenge commits.
        challenge: FinalChallenge,
        /// Alternate terminal inputs if cancellation wins before admission.
        cancellation: Box<ChallengeCancellation>,
    },
    /// Perform ordinary or delegated terminal projection, invalidating Working
    /// when it remains current.
    Accept {
        /// Complete response-time state needed after the append boundary.
        terminal: Box<CommittedGatedFinal>,
    },
}

/// Independent obligations sharing a single challenged-final continuation.
#[derive(Clone)]
pub(crate) struct FinalChallenge {
    /// Whether to spend one work-status challenge.
    pub(super) status: bool,
    /// Pending CLI reply addresses at terminal classification.
    pub(super) replies: Vec<String>,
}

/// Response-time state retained until one gated final candidate commits.
#[derive(Clone)]
pub(crate) struct CommittedGatedFinal {
    /// Exact committed provider response.
    pub(super) response: ProviderResponseFinished,
    /// Whether the response carries a compaction projection.
    pub(super) response_contains_compaction: bool,
    /// Prompt input tokens used by context-size alert policy.
    pub(super) input_tokens: Option<u64>,
    /// Captured context-size alert policy for the prompt.
    pub(super) context_size_alerts: BTreeMap<String, tau_config::settings::ContextSizeAlert>,
    /// Whether the response belongs to a non-tool extension query.
    pub(super) is_non_tool_ext_query: bool,
    /// Connection that reported the response.
    pub(super) source: Option<ConnectionId>,
    /// Exact tool effect withheld until canonical terminal admission.
    pub(super) tool_effect: super::CommittedOutputLengthToolEffect,
    /// Typed reducer selected behind the existing gated-final owner.
    pub(super) reducer: CommittedGatedFinalReducer,
}

/// Typed post-commit reducer selected behind gated-final publication ownership.
#[derive(Clone)]
pub(crate) enum CommittedGatedFinalReducer {
    /// Apply ordinary response effects without final-status invalidation.
    Ordinary,
    /// Apply the existing shared committed-terminal projection.
    Shared,
    /// Apply the automatic-compaction or pending-message-wake reducer.
    AutomaticCompactionOrPendingMessageWake,
    /// Apply the reserved output-length successor terminal reducer.
    OutputLengthContinuationTerminal,
}

/// Inputs lost at prompt cleanup but needed to cancel a parked challenge.
/// The publication already owns the response, including its usage.
#[derive(Clone, Default)]
pub(crate) struct ChallengeCancellation {
    /// Deferred policy match for the unsuccessful, trailer-free terminal.
    pub(super) automatic:
        super::prepared_automatic_compaction_decision::PreparedAutomaticCompactionDecision,
    /// Whether the prompt belongs to a non-tool extension query.
    pub(super) is_non_tool_ext_query: bool,
    /// Connection that reported the candidate.
    pub(super) source: Option<ConnectionId>,
}
