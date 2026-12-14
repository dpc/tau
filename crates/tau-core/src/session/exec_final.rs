//! Exec answers replace the next inference, not the actual provider terminal
//! or the foreground tool result.

use super::*;

impl AgentTree {
    /// Check durable eligibility at publication and again during replay.
    /// Live scheduling, worker ownership and status policy belong to the
    /// harness.
    #[must_use]
    pub fn can_accept_exec_final(&self, answer: &tau_proto::AgentExecFinal) -> bool {
        let AgentHead::Node(node) = answer.through else {
            return false;
        };
        if self.head != Some(node)
            || self.outer_turns.foreground_exec_result != Some(node)
            || answer.agent_id != self.agent_id
            || !self.outer_turn_is_open(&answer.outer_turn_id)
            || answer.text.len() > tau_proto::EXEC_FINAL_MAX_BYTES
            || answer.text.trim().is_empty()
            || !self.exec_has_no_compaction_owner()
        {
            return false;
        }
        let Some(source) = self.inference_dispatches.get(&answer.agent_prompt_id) else {
            return false;
        };
        source.head_move_generation == self.head_move_generation
            && !source.final_status_challenged
            && self
                .prompt_started(&answer.agent_prompt_id)
                .is_some_and(|start| {
                    start.originator == PromptOriginator::User
                        && start.outer_turn_id.as_ref() == Some(&answer.outer_turn_id)
                })
            && self.pending_tool_round_continuation() == Some(&source.checkpoint)
            && self.exec_result_matches(node, source, &answer.call_id)
            && self.exec_has_single_user_activation(&answer.outer_turn_id)
    }

    /// Avoid cloning a standalone recovery payload in continuation validation.
    /// Defer to ordinary inference on failure or unresolved recovery.
    fn exec_has_no_compaction_owner(&self) -> bool {
        if self
            .automatic_compaction_decisions
            .values()
            .any(|decision| {
                decision.state.is_awaiting_start()
                    && (decision.decision.evidence.is_some() || !decision.state.finish_committed())
            })
        {
            return false;
        }
        let Some(transaction) = self
            .compaction_transactions
            .order
            .last()
            .and_then(|id| self.compaction_transactions.get(id))
        else {
            return true;
        };
        matches!(
            transaction.outcome,
            Some(CompactionTransactionOutcome::Succeeded(_))
        ) && transaction.checkpoint.as_ref().map_or_else(
            || transaction.started.resume_through.is_none(),
            |checkpoint| {
                self.inference_dispatches
                    .get(&checkpoint.agent_prompt_id)
                    .is_some_and(|owner| owner.finished)
            },
        )
    }

    /// Match the single aggregate item to the declared tool, independently
    /// of the name and payload returned in the result.
    fn exec_result_matches(
        &self,
        node: NodeId,
        source: &InferenceDispatchFold,
        id: &ToolCallId,
    ) -> bool {
        let Some(aggregate) = self.node(node) else {
            return false;
        };
        let AgentEntry::ToolResults { items } = &aggregate.entry else {
            return false;
        };
        let [result] = items.as_slice() else {
            return false;
        };
        let Some(response) = aggregate.parent_id.and_then(|id| self.node(id)) else {
            return false;
        };
        let AgentEntry::AssistantResponse { output_items, .. } = &response.entry else {
            return false;
        };
        source.response_node == Some(response.id)
            && response.parent_id == source.checkpoint.through.as_option()
            && result.call_id == *id
            && result.status == ToolResultStatus::Success
            && self.terminal_tool_result_node_id(id) == Some(node)
            && output_items.iter().any(|item| {
                matches!(item,
                ContextItem::ToolCall(call) if call.call_id == *id
                    && call.name.as_str() == "exec" && call.tool_type == result.tool_type)
            })
    }

    /// Walk back to the validated initial activation cut, not just the latest
    /// tool checkpoint. Earlier Continue or tool rounds can share this turn.
    fn exec_has_single_user_activation(&self, turn: &tau_proto::AgentOuterTurnId) -> bool {
        let Some(activation) = self
            .outer_turns
            .by_id
            .get(turn)
            .and_then(|fold| fold.activation)
        else {
            return false;
        };
        let mut cursor = self.head;
        while let Some(node) = cursor.and_then(|id| self.node(id)) {
            if node.id == activation {
                return matches!(
                    &node.entry,
                    AgentEntry::UserInput {
                        submission_source: Some(tau_proto::PromptSubmissionSource::HumanUi),
                        inference_activation: true,
                        ..
                    }
                );
            }
            match &node.entry {
                AgentEntry::AssistantResponse { .. }
                | AgentEntry::ToolResults { .. }
                | AgentEntry::UserInput {
                    submission_source: None,
                    inference_activation: false,
                    ..
                } => {}
                _ => return false,
            }
            cursor = node.parent_id;
        }
        false
    }

    /// Whether this assistant node is a harness answer, not a provider
    /// observation with missing usage.
    #[must_use]
    pub fn is_exec_final_node(&self, node: NodeId) -> bool {
        self.indexes.exec_final_nodes.contains(&node)
    }

    /// Return the sole finish still owed after a committed exec answer.
    #[must_use]
    pub fn exec_final_outer_turn_finish_repair(&self) -> Option<tau_proto::AgentOuterTurnId> {
        self.outer_turns
            .active
            .as_ref()
            .filter(|turn| self.outer_turns.exec_final_finish_owed.as_ref() == Some(*turn))
            .cloned()
    }

    pub(super) fn apply_exec_final(
        &mut self,
        parent: Option<NodeId>,
        seq: PersistedAgentEventSeq,
        answer: &tau_proto::AgentExecFinal,
    ) -> NodeId {
        let node = self.append_node_at(
            parent,
            AgentEntry::AssistantResponse {
                accepted_trailer_text: Vec::new(),
                provider_response_id: None,
                backend: None,
                output_items: vec![ContextItem::Message(MessageItem {
                    provider_content: Vec::new(),
                    role: ContextRole::Assistant,
                    content: vec![ContentPart::Text {
                        text: answer.text.clone(),
                    }],
                    phase: Some(tau_proto::MessagePhase::FinalAnswer),
                    responses_raw_json: None,
                })],
                usage: None,
            },
        );
        self.indexes
            .assistant_response_nodes_by_event_seq
            .insert(seq, node);
        self.indexes.exec_final_nodes.insert(node);
        self.outer_turns.exec_final_finish_owed = Some(answer.outer_turn_id.clone());
        node
    }
}
