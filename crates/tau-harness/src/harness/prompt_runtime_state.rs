//! Owns live prompt correlation, dispatch snapshots, and replay continuations.
//!
//! Provider connection routing and compaction transaction ownership remain in
//! their dedicated runtime owners.

use super::prompt_materialization_timing::PrecheckpointMaterializationTiming;
use super::*;

/// Publication phase for one exact uncertain-inference supersession.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum UncertainSupersessionPhase {
    /// The exact terminal is owned but waits for an eligible publication cut.
    Ready,
    /// The exact terminal is queued or parked in interception.
    PublicationPending,
    /// Semantic admission rejected and the exact approved publication is
    /// retained.
    RetainedRetry,
}

/// Runtime-only owner for one exact uncertain ordinary inference supersession.
#[derive(Clone)]
pub(crate) struct PendingUncertainSupersession {
    /// Exact durable terminal that may release the old marked owner.
    pub(crate) terminal: UncertainInferenceTerminal,
    /// Current publication phase for de-duplication and retry arbitration.
    pub(crate) phase: UncertainSupersessionPhase,
}

/// Distinguishes live human supersession from cold interrupted-work recovery.
#[derive(Clone)]
pub(crate) enum UncertainInferenceTerminal {
    /// An authenticated human activation supersedes a live uncertain request.
    Superseded(Box<AgentPromptTerminated>),
    /// Restart failed the old request and owes fresh inference.
    Interrupted(Box<ProviderResponseFinished>),
}

impl UncertainInferenceTerminal {
    /// Returns the exact old request this terminal closes.
    pub(crate) fn agent_prompt_id(&self) -> &AgentPromptId {
        match self {
            Self::Superseded(terminal) => &terminal.agent_prompt_id,
            Self::Interrupted(response) => &response.agent_prompt_id,
        }
    }

    /// Produces the retained canonical terminal without changing its authority.
    pub(crate) fn event(&self) -> Event {
        match self {
            Self::Superseded(terminal) => Event::AgentPromptTerminated((**terminal).clone()),
            Self::Interrupted(response) => Event::ProviderResponseFinished((**response).clone()),
        }
    }
}

/// Trailer permissions frozen when the harness materializes an ordinary prompt.
#[derive(Default)]
pub(super) struct TrailerPrompts {
    /// Prompts that may update their agent's work status.
    pub(super) status: HashSet<AgentPromptId>,
    /// Prompts that may request human action.
    pub(super) attention: HashSet<AgentPromptId>,
}

/// Exact call ownership and reverse links for prompt snapshot retirement.
#[derive(Default)]
struct PromptCallIndex {
    /// Prompt snapshot owner for each provider-emitted tool call.
    by_call: HashMap<ToolCallId, AgentPromptId>,
    /// Exact provider-emitted tool calls retained by each prompt snapshot.
    by_prompt: HashMap<AgentPromptId, HashSet<ToolCallId>>,
    /// Exact call-index entries touched by prompt bookkeeping in tests.
    #[cfg(test)]
    work: usize,
}

/// Runtime-only state associated with provider prompts and their continuations.
#[derive(Default)]
pub(crate) struct PromptRuntimeState {
    /// Newest committed archive and optional separate branch materialization.
    pub(super) recall:
        HashMap<super::compaction_recall::RecallSlot, super::compaction_recall::RecallState>,
    /// Broad synchronous fixtures pump the real worker before returning;
    /// focused ownership tests leave completion delivery explicitly delayed.
    #[cfg(test)]
    pub(super) recall_eager_test_delivery: bool,
    /// Next runtime-only identity for one ordinary queued-steer publication
    /// batch.
    next_ordinary_steer_batch_id: u64,
    /// Content-free pre-checkpoint timing awaiting its exact committed owner.
    pub(super) pending_materialization_timings:
        HashMap<AgentPromptId, PrecheckpointMaterializationTiming>,
    /// Owning transcript agent for every in-flight provider prompt.
    pub(super) agents: HashMap<AgentPromptId, AgentId>,
    /// Ephemeral-agent prompts retained for late provider report filtering.
    pub(super) ephemeral_provider_prompts: HashSet<AgentPromptId>,
    /// Retry correlations that targeted ephemeral agents.
    pub(super) ephemeral_provider_retry_requests: HashSet<tau_proto::RetryPromptRequestId>,
    /// Prompt identifiers already owning a live compact-fact continuation.
    pub(super) pending_dispatches: HashSet<AgentPromptId>,
    /// Provider model captured for each dispatched prompt.
    pub(super) models: HashMap<AgentPromptId, ModelId>,
    /// Cost rates captured at exact provider dispatch.
    pub(super) estimated_cost_rates: HashMap<AgentPromptId, tau_proto::EstimatedApiCostRates>,
    /// Immutable content-free context projection captured at dispatch.
    pub(super) context_limits: HashMap<AgentPromptId, PromptContextLimitSnapshot>,
    /// Effective context-size alerts captured for each prompt.
    pub(super) context_size_alerts:
        HashMap<AgentPromptId, BTreeMap<String, tau_config::settings::ContextSizeAlert>>,
    /// Tool prompts that might trigger a terminal compaction policy.
    pub(super) exec_final_threshold: HashMap<AgentPromptId, tau_proto::TokenCount>,
    /// Automatic-compaction policies frozen with each prompt.
    pub(super) compaction_policies:
        HashMap<AgentPromptId, BTreeMap<String, tau_config::settings::CompactionPolicy>>,
    /// Proactive projection paired with each compaction policy snapshot.
    /// Prompts whose stream exposed semantic output.
    pub(super) semantic_output: HashSet<AgentPromptId>,
    /// Stale owner reports waiting for their durable closer.
    pub(super) pending_stale_provider_responses:
        HashMap<AgentPromptId, PendingStaleProviderResponse>,
    /// Restored prompt activations waiting for runtime handlers.
    pub(super) pending_replay_activation_occurrences:
        HashMap<AgentId, Vec<ReplayPromptActivationOccurrence>>,
    /// Restored uncertain owners waiting for materialized activation.
    pub(super) pending_replay_uncertain_stale: HashMap<AgentId, AgentPromptTerminated>,
    /// Exact HumanUI/live-activation supersessions owned per loaded agent.
    pub(super) pending_uncertain_supersessions: HashMap<AgentId, PendingUncertainSupersession>,
    /// Harness route failures awaiting durable terminal response commit.
    pub(super) local_route_failures: HashSet<AgentPromptId>,
    /// Rejected completion-bearing steers waiting for branch reselection.
    pub(super) pending_publish_completions: HashMap<AgentId, AgentPublishCompletion>,
    /// Initial prompts awaiting their first materialized provider prompt.
    pub(super) pending_initial_correlations: HashMap<AgentId, InitialPromptCorrelation>,
    /// Provider operation and resume policy for each prompt.
    pub(super) operations: HashMap<AgentPromptId, (tau_proto::PromptOperation, bool)>,
    /// Effective tool specifications captured for each prompt.
    pub(super) tool_specs: HashMap<AgentPromptId, Vec<tau_proto::ToolSpec>>,
    /// Frozen permissions for model-authored response trailers.
    pub(super) trailer_prompts: TrailerPrompts,
    /// Exact chosen connections for aliases participating in scoped selection.
    pub(super) backing_tool_connections:
        HashMap<AgentPromptId, HashMap<ToolName, tau_proto::ConnectionId>>,
    /// Generated signatures and generic ordered streams (even with explicit
    /// signatures) depend on the registering connection's Hello. Direct
    /// reconnect behavior is independent.
    pub(super) automatic_exec_connections:
        HashMap<AgentPromptId, HashMap<ToolName, tau_proto::ConnectionId>>,
    /// Private sandbox image authority lives as long as the frozen tools.
    pub(super) print_images: HashMap<AgentPromptId, super::codemode_routing::PrintGrant>,
    /// Hidden ordinary-tool invocation policies frozen with each prompt.
    pub(super) tool_invocation_policies:
        HashMap<AgentPromptId, HashMap<ToolName, tau_proto::ToolInvocationPolicy>>,
    /// Bidirectional links between tool calls and their prompt snapshots.
    calls: PromptCallIndex,
    /// Branch-local tool repair examples already shown to the model.
    pub(super) shown_tool_failure_examples: HashSet<(AgentId, ToolName, String)>,
}

impl PromptRuntimeState {
    /// Allocates one process-local identity for an ordinary queued-steer batch.
    pub(super) fn allocate_ordinary_steer_batch_id(
        &mut self,
    ) -> super::interception::OrdinarySteerBatchId {
        let id = super::interception::OrdinarySteerBatchId(self.next_ordinary_steer_batch_id);
        self.next_ordinary_steer_batch_id = self
            .next_ordinary_steer_batch_id
            .checked_add(1)
            .expect("ordinary steer batch identity space exhausted");
        id
    }

    /// Returns the prompt snapshot that owns one provider-emitted tool call.
    pub(crate) fn tool_call_prompt(&self, call_id: &ToolCallId) -> Option<&AgentPromptId> {
        self.calls.by_call.get(call_id)
    }

    /// Records one call-to-prompt backreference, defensively replacing an older
    /// owner and retiring its snapshots when that call was its last member.
    pub(super) fn record_tool_call_prompt(
        &mut self,
        call_id: ToolCallId,
        prompt_id: AgentPromptId,
    ) {
        if self.calls.by_call.get(&call_id) == Some(&prompt_id) {
            return;
        }
        if let Some(previous) = self
            .calls
            .by_call
            .insert(call_id.clone(), prompt_id.clone())
        {
            self.remove_prompt_backreference(&previous, &call_id);
        }
        self.calls
            .by_prompt
            .entry(prompt_id)
            .or_default()
            .insert(call_id);
        #[cfg(test)]
        {
            self.calls.work += 1;
        }
    }

    /// Removes one actually-present call backreference and retires prompt
    /// snapshots only when no call remains for that prompt.
    pub(super) fn remove_tool_call_prompt(&mut self, call_id: &str) {
        let Some((call_id, prompt_id)) = self.calls.by_call.remove_entry(call_id) else {
            return;
        };
        self.remove_prompt_backreference(&prompt_id, &call_id);
    }

    /// Clears one prompt snapshot and every exact call backreference it owns.
    pub(super) fn clear_prompt_tool_snapshot(&mut self, prompt_id: &AgentPromptId) {
        self.tool_specs.remove(prompt_id);
        self.exec_final_threshold.remove(prompt_id);
        self.trailer_prompts.status.remove(prompt_id);
        self.trailer_prompts.attention.remove(prompt_id);
        self.backing_tool_connections.remove(prompt_id);
        self.automatic_exec_connections.remove(prompt_id);
        self.print_images.remove(prompt_id);
        self.tool_invocation_policies.remove(prompt_id);
        if let Some(call_ids) = self.calls.by_prompt.remove(prompt_id) {
            for call_id in call_ids {
                #[cfg(test)]
                {
                    self.calls.work += 1;
                }
                if self.calls.by_call.get(&call_id) == Some(prompt_id) {
                    self.calls.by_call.remove(&call_id);
                }
            }
        }
    }

    /// Returns whether no tool call retains a prompt snapshot in tests.
    #[cfg(test)]
    pub(super) fn tool_call_prompts_is_empty(&self) -> bool {
        self.calls.by_call.is_empty()
    }

    /// Returns exact call-index work performed in tests.
    #[cfg(test)]
    pub(super) fn tool_call_index_work(&self) -> usize {
        self.calls.work
    }

    /// Removes one reverse backreference and retires an empty prompt snapshot.
    fn remove_prompt_backreference(&mut self, prompt_id: &AgentPromptId, call_id: &ToolCallId) {
        #[cfg(test)]
        {
            self.calls.work += 1;
        }
        let Some(call_ids) = self.calls.by_prompt.get_mut(prompt_id) else {
            // ast-grep-ignore: debug-assert-expression-must-not-mutate
            debug_assert!(false, "forward prompt-call index lacked reverse owner");
            return;
        };
        call_ids.remove(call_id);
        let retire = call_ids.is_empty();
        if retire {
            self.calls.by_prompt.remove(prompt_id);
            self.tool_specs.remove(prompt_id);
            self.exec_final_threshold.remove(prompt_id);
            self.trailer_prompts.status.remove(prompt_id);
            self.trailer_prompts.attention.remove(prompt_id);
            self.backing_tool_connections.remove(prompt_id);
            self.automatic_exec_connections.remove(prompt_id);
            self.print_images.remove(prompt_id);
            self.tool_invocation_policies.remove(prompt_id);
        }
    }
}

#[cfg(test)]
mod tests;
