//! Volatile, observation-only provenance. Nothing here schedules provider work.

use std::collections::HashSet;

use tau_core::{AgentTree, NodeId, PersistedAgentEventSeq};
use tau_proto::AgentPromptId;

use super::PendingMessageWake;

/// Source occurrences not yet consumed by an inference on their branch.
#[derive(Debug, Default)]
pub(crate) struct PromptTriggers {
    /// First journal position outside the recovered prefix.
    pub(crate) first_live: PersistedAgentEventSeq,
    /// Activating submissions and steers, with live background receipt proof.
    pub(crate) prompts: Vec<(PersistedAgentEventSeq, bool)>,
    /// Predecessor verdict captured before the successor checkpoint folds.
    pub(crate) claim: Option<(AgentPromptId, Option<bool>)>,
    /// The one proven-fresh checkpoint eligible to emit output or pass lineage
    /// on.
    pub(crate) fresh_prompt: Option<AgentPromptId>,
    /// Provenance carried across one live standalone transaction. Its absence
    /// on restart keeps a reconstructed successor silent.
    compact: Option<(tau_proto::CompactionTransactionId, Option<bool>)>,
}

impl PromptTriggers {
    /// Preserve the rejected inference or previous transaction, not the
    /// standalone model output. Proactive work still needs activating input.
    pub(crate) fn start_compaction(
        &mut self,
        start: &tau_proto::AgentStandaloneCompactionStarted,
        turn: Option<bool>,
    ) {
        use tau_proto::StandaloneCompactionTrigger as Trigger;
        let inherited = match &start.trigger {
            Trigger::ReactiveContextOverflow {
                failed_agent_prompt_id,
            } => Some(self.fresh_prompt.as_ref() == Some(failed_agent_prompt_id)),
            Trigger::AutomaticThresholdEvidence { .. } => turn,
            Trigger::AutomaticContextRetreat {
                failed_transaction_id,
                ..
            }
            | Trigger::AutomaticOutputLengthContinuation {
                failed_transaction_id,
            } => self.compact_lineage(failed_transaction_id),
            _ => Some(false),
        };
        self.compact = Some((start.transaction_id.clone(), inherited));
    }

    /// Only a matching transaction started in this run can transfer lineage.
    pub(crate) fn compact_lineage(&self, id: &tau_proto::CompactionTransactionId) -> Option<bool> {
        self.compact
            .as_ref()
            .filter(|(owner, _)| owner == id)
            .map_or(Some(false), |(_, lineage)| *lineage)
    }

    /// Resolve an open turn only through its exact last proven prompt.
    pub(crate) fn turn_lineage(
        &self,
        tree: &AgentTree,
        turn: Option<&tau_proto::AgentOuterTurnId>,
    ) -> Option<bool> {
        turn.map(|turn| {
            self.fresh_prompt
                .as_ref()
                .and_then(|id| tree.prompt_started(id))
                .and_then(|start| start.outer_turn_id.as_ref())
                == Some(turn)
        })
    }

    /// Resolve original source positions, even for deferred materialization.
    /// Reuse the scheduler's exact set of acknowledged branch nodes.
    pub(crate) fn acknowledge(
        &mut self,
        tree: &AgentTree,
        branch: &HashSet<NodeId>,
        wakes: &std::collections::VecDeque<PendingMessageWake>,
        checkpoint: Option<&AgentPromptId>,
    ) {
        let mut sources = None;
        let mut include = |fresh: bool| {
            sources = Some(sources.unwrap_or(true) && fresh);
        };
        self.prompts.retain(|(seq, live_completion)| {
            let selected = tree
                .node_for_durable_event_seq(*seq)
                .filter(|node| branch.contains(node));
            if let Some(node) = selected {
                // Recovery can enqueue an activating background completion
                // after the cut. Its newly written notice is not proof of a
                // newly observed terminal.
                include(
                    seq.get() >= self.first_live.get()
                        && (*live_completion
                            || !tree.node_has_background_completion_prompt_provenance(node)),
                );
            }
            selected.is_none()
        });
        for wake in wakes {
            if wake.node_id.is_some_and(|node| branch.contains(&node))
                && !wake
                    .delivery_schedule
                    .as_ref()
                    .is_some_and(super::DeliverySchedule::is_pull_only)
            {
                let recovered = matches!(
                    wake.source,
                    super::PendingMessageWakeSource::AgentMessageReceived {
                        live_receipt: false,
                        ..
                    }
                );
                include(
                    !recovered && wake.source.durable_event_seq().get() >= self.first_live.get(),
                );
            }
        }
        if let Some(id) = checkpoint {
            let fresh = self.claim.take().is_some_and(|(claimed, inherited)| {
                claimed == *id
                    && sources.into_iter().chain(inherited).reduce(|a, b| a && b) == Some(true)
            });
            self.fresh_prompt = fresh.then(|| id.clone());
        }
    }
}
