//! Queued activation and provider-prompt dispatch state.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use tau_proto::AgentPromptId;

use super::{ActivationDispatchState, PendingCancel, PendingMessageWake, PendingPrompt};
use crate::harness::catalog_window::CatalogWindow;
use crate::prompt::provider_switch_warning::ProviderSwitchWarning;

/// Queued work and provider-prompt dispatch bookkeeping for one agent.
#[derive(Debug)]
pub(crate) struct AgentDispatchState {
    /// Runtime-only provider presentation of changing effective catalogs.
    pub(crate) catalog: Option<CatalogWindow>,
    /// Live pacing deadline, consumed by the scheduler rather than by input
    /// arrivals.
    pub(crate) turn_not_before: Option<Instant>,
    /// Observer provenance scoped to this live agent incarnation.
    pub(crate) prompt_triggers: super::prompt_triggers::PromptTriggers,
    /// Runtime-only count of completed responses containing visible assistant
    /// text.
    pub(crate) visible_response_generation: u64,
    /// Process-local omission warning state, reset when the agent is loaded.
    pub(crate) provider_switch_warning: ProviderSwitchWarning,
    /// Most recent successful provider dispatch, for cache-miss alert
    /// eligibility.
    pub(crate) last_provider_dispatch: Option<ProviderDispatch>,
    /// Agent prompt id of the prompt currently in flight for this agent, or
    /// `None` if nothing is pending.
    pub(crate) in_flight_prompt: Option<AgentPromptId>,
    /// Per-agent prompt queue: prompts waiting to be dispatched once this
    /// agent's `turn_state` returns to `Idle`. Other loaded agents dispatch
    /// independently; the provider extension
    /// serializes its own consumption of `AgentPromptCreated`.
    pub(crate) pending_prompts: VecDeque<PendingPrompt>,
    /// Discovery owns a deferred FIFO steer fold; no new dispatch may pass it.
    pub(crate) discovery_fold_pending: bool,
    /// Canonical incoming facts waiting to activate one coalesced agent turn.
    pub(crate) pending_message_wakes: VecDeque<PendingMessageWake>,
    /// Cold output custody must drain before any new capture can reserve space.
    /// Restored processes never resume, so no per-call capture slots are
    /// minted.
    pub(crate) restored_tool_output_debt: bool,
    /// Replay found a committed activation after the latest completed dispatch.
    pub(crate) pending_replay_activation: bool,
    /// Whether terminal teardown has begun and new work must be rejected.
    pub(crate) terminating: bool,
    /// Invalidates trigger publications still parked behind interception.
    pub(crate) inline_compaction_generation: u64,
    /// Live inline request, never reconstructed from transcript history.
    pub(crate) inline_compaction: Option<InlineCompaction>,
    /// Durable standalone-compaction runtime projection.
    pub(crate) activation_dispatch: ActivationDispatchState,
    /// Pending user/control-plane request to stop this conversation at
    /// the next stable turn boundary. Stored like queued prompts so
    /// races between provider responses and UI cancel events are
    /// resolved by the conversation state machine instead of by the UI
    /// boundary.
    pub(crate) pending_cancel: Option<PendingCancel>,
    /// Most recent materialized prompt emitted for this conversation.
    /// The next prompt can reference its message prefix instead of
    /// repeating the full conversation history.
    pub(crate) last_prompt_id: Option<AgentPromptId>,
    /// Next per-agent index used when minting an [`AgentPromptId`] for this
    /// conversation. Initialized from the known agent event stream when the
    /// agent is loaded, then incremented for each materialized provider prompt.
    pub(crate) next_prompt_index: u64,
    /// Whether [`Self::next_prompt_index`] has been initialized from the loaded
    /// agent state for this harness run.
    pub(crate) prompt_index_initialized: bool,
    /// Correlation owned by one admitted prompt's first ordinary inference.
    pub(crate) next_prompt: Option<PromptCorrelation>,
}

/// A committed trigger awaiting dispatch or owned by one finite attempt.
#[derive(Debug)]
pub(crate) struct InlineCompaction {
    /// Exact occurrence; passive input may follow it before dispatch.
    pub(crate) node: tau_core::NodeId,
    /// Destination selected by the inline command.
    pub(crate) model: tau_proto::ModelId,
    /// Bound at checkpoint claim; only a retry-safe failure can transfer it.
    pub(crate) attempt: Option<AgentPromptId>,
}

/// One transient UI correlation; hints cannot outlive their request IDs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PromptCorrelation {
    /// UI-selected identity echoed on the first ordinary inference.
    pub(crate) ctx_id: String,
    /// Optional decoding guidance from the same occurrence.
    pub(crate) response_schema: Option<(tau_proto::AgentHead, Box<serde_json::Value>)>,
}

/// Live request timing for one agent, discarded on unload.
#[derive(Debug)]
pub(crate) struct ProviderDispatch {
    /// Prompt whose diagnostic this timing can classify.
    prompt: AgentPromptId,
    /// Monotonic time when the harness routed the request.
    at: Instant,
    /// Whether the provider has already reported the terminal for pacing.
    completed: bool,
    /// Whether this dispatch followed a known idle gap.
    after_idle: bool,
}

impl ProviderDispatch {
    /// Record the gap regardless of whether either request had a cache miss.
    pub(crate) fn record(previous: &mut Option<Self>, prompt: AgentPromptId, at: Instant) {
        let after_idle = previous
            .as_ref()
            .is_some_and(|last| at.saturating_duration_since(last.at) > Duration::from_secs(300));
        *previous = Some(Self {
            prompt,
            at,
            completed: false,
            after_idle,
        });
    }

    /// Accept the first terminal for the latest request routed by this
    /// incarnation.
    pub(crate) fn complete(&mut self, prompt: &AgentPromptId) -> bool {
        &self.prompt == prompt && !std::mem::replace(&mut self.completed, true)
    }

    /// Only classify diagnostics for the dispatch that supplied the gap.
    pub(crate) fn followed_idle_gap(&self, prompt: &AgentPromptId) -> bool {
        self.after_idle && &self.prompt == prompt
    }
}

impl AgentDispatchState {
    /// Retire both the committed control and any uncommitted inline intent.
    pub(crate) fn invalidate_inline_compaction(&mut self) {
        self.inline_compaction = None;
        self.inline_compaction_generation = self.inline_compaction_generation.wrapping_add(1);
    }

    /// Discard queued prompts and any discovery-owned intent to fold them.
    pub(crate) fn clear_pending_prompts(&mut self) {
        self.pending_prompts.clear();
        self.discovery_fold_pending = false;
    }
}
