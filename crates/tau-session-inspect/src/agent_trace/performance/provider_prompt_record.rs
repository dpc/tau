//! Serialized provider-prompt projection row.

use serde::Serialize;
use tau_proto::{AgentId, AgentOuterTurnId, AgentPromptId, FinalStatusDisposition, ModelId};

/// Mutually exclusive evidence from the two canonical terminal types.
#[derive(Serialize)]
#[serde(untagged)]
pub(super) enum TerminalKind {
    /// A response with a final-status decision.
    Response {
        #[serde(skip_serializing_if = "Option::is_none")]
        dispatch_to_first_semantic_us: Option<u64>,
        final_status_disposition: FinalStatusDisposition,
    },
    /// A failed attempt with a planned, possibly unstarted retry.
    Failure {
        #[serde(skip_serializing_if = "Option::is_none")]
        dispatch_to_first_semantic_us: Option<u64>,
        retry_successor_agent_prompt_id: AgentPromptId,
    },
}

/// Serialized provider occurrence without content payloads.
#[derive(Serialize)]
pub(super) struct ProviderPromptRecord<'a> {
    /// Row discriminator.
    pub(super) record_type: &'static str,
    /// Journal owning the occurrence.
    pub(super) agent_id: &'a AgentId,
    /// Stable provider-prompt correlation ID.
    pub(super) agent_prompt_id: &'a AgentPromptId,
    /// Owning outer turn when recorded at materialization.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) outer_turn_id: Option<&'a AgentOuterTurnId>,
    /// Terminal-specific evidence when present.
    #[serde(flatten)]
    pub(super) terminal: Option<&'a TerminalKind>,
    /// Provider-qualified materialized model ID.
    pub(super) model: &'a ModelId,
    /// Authoritative prompt-start journal sequence.
    pub(super) journal_seq: u64,
    /// Authoritative terminal journal sequence when selected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) terminal_journal_seq: Option<u64>,
    /// Relative prompt-materialization time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) at_us: Option<u64>,
    /// Relative terminal-response time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) terminal_at_us: Option<u64>,
    /// Qualified append-invocation wall interval.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) recorded_at_wall_elapsed_us: Option<u64>,
    /// Whether canonical terminal evidence exists.
    pub(super) terminal_present: bool,
    /// Present response-local input tokens.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) prompt_sent_tokens: Option<u64>,
    /// Present capped cached-input tokens.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) prompt_cached_tokens: Option<u64>,
    /// Present response-local output tokens.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) response_received_tokens: Option<u64>,
    /// Present stored estimated cost increment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) estimated_api_cost_picodollars: Option<u64>,
}
