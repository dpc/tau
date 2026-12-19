//! Active outer-turn state and terminal-processing obligations.

use std::collections::{BTreeMap, BTreeSet};

use super::{AgentTurnState, OuterTurnRuntimeState, OutputLengthContinuationState, WorkStatus};

/// Live branch ownership until challenge guidance transfers to a checkpoint.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ChallengeBranch {
    /// Folded response tail shared by all steers in this batch.
    pub(crate) response: tau_proto::AgentHead,
    /// Latest committed steer, or the response before the first steer.
    pub(crate) through: tau_proto::AgentHead,
}

/// Runtime fanout guard for one watched outer turn.
#[derive(Debug)]
pub(crate) struct PromptWatchTurn {
    /// Actual turn identity, shared across provider continuations.
    pub(crate) id: tau_proto::AgentOuterTurnId,
    /// A resumed turn may already have durable receipts from the prior runtime.
    pub(crate) resumed: bool,
    /// Watchers already offered this notice, including intercepted deliveries.
    pub(crate) offered: BTreeSet<String>,
}

/// Exclusive runtime phase of one eager automatic-compaction transaction.
#[derive(Debug, Default)]
pub(crate) enum AutomaticCompactionRuntimeState {
    /// No eager decision or protected start is pending.
    #[default]
    None,
    /// A committed terminal decision is owed by its outer-turn finish.
    DecisionOwed(tau_proto::CompactionTransactionId),
    /// The decision's protected start awaits interception or persistence.
    StartPending(tau_proto::CompactionTransactionId),
}

impl AutomaticCompactionRuntimeState {
    /// Return the transaction correlation owned by either pending phase.
    pub(crate) fn transaction_id(&self) -> Option<&tau_proto::CompactionTransactionId> {
        match self {
            Self::None => None,
            Self::DecisionOwed(transaction_id) | Self::StartPending(transaction_id) => {
                Some(transaction_id)
            }
        }
    }

    /// Return the decision correlation only while the outer-turn finish owes
    /// it.
    pub(crate) fn decision_id(&self) -> Option<&tau_proto::CompactionTransactionId> {
        match self {
            Self::DecisionOwed(transaction_id) => Some(transaction_id),
            Self::None | Self::StartPending(_) => None,
        }
    }

    /// Return whether the protected start owns `transaction_id`.
    pub(crate) fn start_is_pending_for(
        &self,
        transaction_id: &tau_proto::CompactionTransactionId,
    ) -> bool {
        matches!(self, Self::StartPending(pending) if pending == transaction_id)
    }

    /// Record a committed eager decision awaiting its outer-turn finish.
    pub(crate) fn record_decision(&mut self, transaction_id: tau_proto::CompactionTransactionId) {
        *self = Self::DecisionOwed(transaction_id);
    }

    /// Record the protected start while it awaits interception or persistence.
    pub(crate) fn record_start(&mut self, transaction_id: tau_proto::CompactionTransactionId) {
        *self = Self::StartPending(transaction_id);
    }

    /// Clear only the decision phase after its outer-turn finish commits.
    pub(crate) fn clear_decision(&mut self) {
        if matches!(self, Self::DecisionOwed(_)) {
            *self = Self::None;
        }
    }

    /// Clear the protected start only when its exact correlation settles.
    pub(crate) fn clear_start(&mut self, transaction_id: &tau_proto::CompactionTransactionId) {
        if self.start_is_pending_for(transaction_id) {
            *self = Self::None;
        }
    }
}

/// Runtime state owned by the active outer turn and its terminal processing.
#[derive(Debug)]
pub(crate) struct AgentTurnRuntimeState {
    /// Watchers of committed direct input awaiting its ordinary turn start.
    pub(crate) pending_prompt_watchers: Vec<(tau_core::PersistedAgentEventSeq, Vec<String>)>,
    /// Recipients already offered a notice for this exact outer turn.
    pub(crate) prompt_watch_deliveries: Option<PromptWatchTurn>,
    /// Internal provider/tool phase for the active turn.
    pub(crate) turn_state: AgentTurnState,
    /// Last externally published runtime state, independent of internal
    /// continuation bookkeeping that may temporarily use `Idle`.
    pub(crate) published_runtime_state: tau_proto::AgentRuntimeState,
    /// Runtime-scoped outer agent-turn generation used by provider-status
    /// notifications.
    pub(crate) turn_generation: tau_proto::AgentOuterTurnGeneration,
    /// Runtime-only semantic progress reported through status trailers.
    pub(crate) work_status: WorkStatus,
    /// Branch still owed a same-turn challenge continuation.
    pub(crate) challenge_branch: Option<ChallengeBranch>,
    /// Whether the final canonical prompt of the current outer turn exposed
    /// status.
    pub(crate) terminal_status_was_available: bool,
    /// Whether the accepted terminal may create an outer-finish notice.
    pub(crate) terminal_notice_eligible: bool,
    /// The latest turn reached a normal, committed finish (including roles
    /// without status trailers).
    pub(crate) finished_normally: bool,
    /// Pending idle policy, discarded with this loaded agent.
    pub(crate) idle_compaction: Option<super::IdleCompaction>,
    /// Exact outer turn whose live terminal may arm finish-time policies.
    pub(crate) terminal_outer_turn_id: Option<tau_proto::AgentOuterTurnId>,
    /// Alert policy frozen with the final accepted prompt of that turn.
    pub(crate) terminal_context_size_alerts:
        BTreeMap<String, tau_config::settings::ContextSizeAlert>,
    /// Exclusive eager decision/start phase for automatic compaction.
    pub(crate) automatic_compaction: AutomaticCompactionRuntimeState,
    /// Typed runtime ownership of the open turn and its write-pending finish.
    pub(crate) outer_turn: OuterTurnRuntimeState,
    /// A delayed finish or its UI rejection must recheck queued input.
    pub(crate) advance_queue_after_finish: bool,
    /// Named runtime state for the current reasoning-only run's continuation.
    pub(crate) output_length_continuation: OutputLengthContinuationState,
    /// Whether the current turn was caused only by lifecycle notifications.
    pub(crate) lifecycle_notification_only_turn: bool,
}

impl AgentTurnRuntimeState {
    /// Bind an admitted output-length descendant to its original turn and
    /// budget.
    pub(crate) fn activate_output_length_checkpoint(
        &mut self,
        checkpoint: &tau_proto::AgentInferenceDispatchStarted,
        owner: tau_proto::OutputLengthContinuationOwner,
    ) {
        self.outer_turn = OuterTurnRuntimeState::Active(owner.outer_turn_id.clone());
        self.output_length_continuation =
            OutputLengthContinuationState::Active(super::OutputLengthContinuationDispatch {
                plan: super::OutputLengthContinuationPlan {
                    agent_prompt_id: checkpoint.agent_prompt_id.clone(),
                    owner,
                    dispatch: super::InferenceDispatchOwnership {
                        model: checkpoint.model.clone(),
                        operation: checkpoint.operation,
                        activation_cut: checkpoint.activation_cut,
                    },
                },
                through: checkpoint.through,
            });
    }
}

#[cfg(test)]
mod tests;
