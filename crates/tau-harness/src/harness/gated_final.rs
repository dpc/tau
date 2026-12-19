//! Publication-local gated-final continuation state.

use std::collections::BTreeMap;

use tau_proto::{ConnectionId, ProviderResponseFinished, ProviderTokenUsage};

use super::prepared_automatic_compaction_decision::PreparedAutomaticCompactionDecision;
use super::provider_attempt_admission::PreparedProviderProbe;
use super::response_trailer::ResponseTrailer;

/// Alternate interpretation retained until the exact branch admits the event.
#[derive(Clone)]
pub(crate) struct TrailerAdmission {
    /// Provider output with main-only controls restored to prose.
    pub(super) vetoed_response: ProviderResponseFinished,
    /// Remaining accepted controls, in their original order.
    pub(super) vetoed_trailers: Vec<ResponseTrailer>,
    /// Reducer prepared against the vetoed response.
    pub(super) vetoed_disposition: GatedFinalDisposition,
    /// Live state delayed because a status veto can affect terminal policy.
    pub(super) effects: Option<DeferredTrailerEffects>,
    /// Success effects withheld if the vetoed interpretation exceeds the wire
    /// limit.
    pub(super) size_choice: Option<DeferredTrailerSizeChoice>,
}

/// Effects that can only consume state after one candidate is admitted.
#[derive(Clone)]
pub(super) struct DeferredTrailerEffects {
    /// Policy effects when all originally authorized controls commit.
    pub(super) allowed: PreparedAutomaticCompactionDecision,
    /// Policy effects when the live veto applies.
    pub(super) vetoed: PreparedAutomaticCompactionDecision,
    /// Trailer-free policy effects if cancellation replaces the success.
    pub(super) canceled: PreparedAutomaticCompactionDecision,
    /// Whether the authorized terminal settles the turn.
    pub(super) allowed_settles_turn: bool,
    /// The vetoed terminal can settle even when the allowed variant calls
    /// tools.
    pub(super) vetoed_settles_turn: bool,
    /// Prompt-frozen context size notices.
    pub(super) context_size_alerts: BTreeMap<String, tau_config::settings::ContextSizeAlert>,
}

/// Provider outcomes dependent on which interpretation fits delivery.
#[derive(Clone)]
pub(super) struct DeferredTrailerSizeChoice {
    /// Whether the successful candidate declared foreground work.
    pub(super) has_tool_calls: bool,
    /// Generation-qualified probe that only a deliverable success may resolve.
    pub(super) probe: Option<PreparedProviderProbe>,
    /// Original cache counters used to record a successful response.
    pub(super) reported_usage: Option<ProviderTokenUsage>,
    /// Status availability for the bounded error's final-turn policy.
    pub(super) vetoed_status_was_available: Option<bool>,
}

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
