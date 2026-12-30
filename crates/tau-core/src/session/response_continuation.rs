//! Durable response-level continuation authority, independent of message phase.

use super::*;

impl AgentTree {
    /// Return canonical ordinary continuation debt, whether an explicit
    /// response or a completed foreground tool round still owes the next
    /// sampling.
    #[must_use]
    pub fn pending_inference_continuation(
        &self,
    ) -> Option<&tau_proto::AgentInferenceDispatchStarted> {
        self.pending_inference_boundary().map(|(source, _)| source)
    }

    /// Return the selected unclaimed checkpoint and its canonical closing node,
    /// independently of passive context appended since the round closed.
    #[must_use]
    pub fn pending_inference_boundary(
        &self,
    ) -> Option<(&tau_proto::AgentInferenceDispatchStarted, AgentHead)> {
        self.pending_response_boundary()
            .or_else(|| self.pending_tool_round_boundary())
    }

    /// Return the exact source of an unclaimed, selected, closed tool round.
    /// Tool declarations and the canonical aggregate prove completion; runtime
    /// callbacks, event metadata, and passive background notices do not.
    #[must_use]
    pub fn pending_tool_round_continuation(
        &self,
    ) -> Option<&tau_proto::AgentInferenceDispatchStarted> {
        self.pending_tool_round_boundary().map(|(source, _)| source)
    }

    fn pending_tool_round_boundary(
        &self,
    ) -> Option<(&tau_proto::AgentInferenceDispatchStarted, AgentHead)> {
        let (source, through) = self.unclaimed_tool_round()?;
        self.is_ancestor_head(through, self.head.map_or(AgentHead::Root, AgentHead::Node))
            .then_some((&source.checkpoint, through))
    }

    /// Match a queued continuation to its exact closed aggregate even after
    /// branch departure. This proves ownership for retirement, not dispatch.
    #[must_use]
    pub fn owns_unclaimed_tool_round(
        &self,
        prompt: &tau_proto::AgentPromptId,
        node: NodeId,
    ) -> bool {
        self.unclaimed_tool_round()
            .is_some_and(|(source, through)| {
                &source.checkpoint.agent_prompt_id == prompt && through == AgentHead::Node(node)
            })
    }

    fn unclaimed_tool_round(&self) -> Option<(&InferenceDispatchFold, AgentHead)> {
        if !self.pending_tool_rounds.is_empty() {
            return None;
        }
        let source = self.tool_round_continuation_source()?;
        Some((source, self.completed_tool_round_head(source)?))
    }

    /// Restore only the exact open turn of a selected interrupted foreground
    /// round. A partially canceled round must not regain execution authority
    /// when restart repairs its remaining calls.
    #[must_use]
    pub fn interrupted_tool_round_outer_turn(&self) -> Option<tau_proto::AgentOuterTurnId> {
        let source = self.tool_round_continuation_source()?;
        if !self.dispatch_is_on_selected_branch(source) {
            return None;
        }
        let round = self.pending_tool_rounds.get(&source.response_node?)?;
        if round
            .terminal_results
            .values()
            .any(|item| matches!(item.status, ToolResultStatus::Cancelled { .. }))
        {
            return None;
        }
        self.prompt_started(&source.checkpoint.agent_prompt_id)?
            .outer_turn_id
            .clone()
    }

    /// Select the canonical source shared by unfinished and completed
    /// tool-round recovery, leaving standalone and output-length ownership
    /// untouched. Callers check selection before granting execution.
    fn tool_round_continuation_source(&self) -> Option<&InferenceDispatchFold> {
        let source = self
            .inference_dispatches
            .get(self.inference_dispatch_order.last()?)?;
        if !source.finished
            || !self.dispatch_belongs_to_open_turn(source)
            || !self.inference_checkpoint_allows_interrupted_retry(&source.checkpoint)
            || source.recovery_disposition != tau_proto::ContextRecoveryDisposition::None
            || source.output_length_disposition != tau_proto::OutputLengthDisposition::None
            || !matches!(
                source.provider_stop_reason,
                Some(
                    tau_proto::ProviderStopReason::ToolCalls
                        | tau_proto::ProviderStopReason::EndTurn
                )
            )
        {
            return None;
        }
        self.standalone_allows_continuation(source)
            .then_some(source)
    }

    /// A standalone owner retains its own recovery contract, including
    /// failure. An older failure must not suppress a later ordinary round.
    fn standalone_allows_continuation(&self, source: &InferenceDispatchFold) -> bool {
        match self.standalone_compaction_recovery() {
            None => true,
            Some(StandaloneCompactionRecovery::Blocked { failed, .. }) => self
                .compaction_transactions
                .get(&failed.transaction_id)
                .and_then(|transaction| transaction.failure_event_seq)
                .is_some_and(|seq| seq.get() < source.durable_event_seq.get()),
            Some(_) => false,
        }
    }

    /// Resolve a response's complete tool aggregate without relying on callback
    /// state or the provider's stop-reason label.
    pub(super) fn completed_tool_round_head(
        &self,
        source: &InferenceDispatchFold,
    ) -> Option<AgentHead> {
        let response = self.node(source.response_node?)?;
        let AgentEntry::AssistantResponse { output_items, .. } = &response.entry else {
            return None;
        };
        let mut calls = output_items.calls();
        let node = self.terminal_tool_result_node_id(calls.next()?.id)?;
        let aggregate = self.node(node)?;
        let AgentEntry::ToolResults { items } = &aggregate.entry else {
            return None;
        };
        (aggregate.parent_id == Some(response.id)
            && !items.calls().any(|call| call.cancelled)
            && calls.all(|call| self.terminal_tool_result_node_id(call.id) == Some(node)))
        .then_some(AgentHead::Node(node))
    }

    /// Count accepted explicit continuations on the selected branch in the
    /// current outer turn. Compaction and process restart do not reset the
    /// bound.
    #[must_use]
    pub fn response_continuation_count(&self) -> usize {
        self.inference_dispatches
            .values()
            .filter(|dispatch| {
                dispatch.provider_stop_reason == Some(tau_proto::ProviderStopReason::Continue)
                    && self.response_continuation_dispatch_is_selected(dispatch)
            })
            .count()
    }

    /// Return the open outer turn containing a selected explicit continuation.
    /// This also retains ownership across a claimed but interrupted successor.
    #[must_use]
    pub fn response_continuation_outer_turn(&self) -> Option<tau_proto::AgentOuterTurnId> {
        (self.response_continuation_count() != 0)
            .then(|| self.outer_turns.active.clone())
            .flatten()
    }

    /// Restore runtime ownership only for selected work. Claimed Continue
    /// ancestors still count against the original turn if its branch returns,
    /// but do not by themselves make an independent activation part of it.
    #[must_use]
    pub fn restored_response_turn(
        &self,
        inference: Option<&InferenceDispatchRecovery>,
        compaction: Option<&StandaloneCompactionRecovery>,
    ) -> Option<tau_proto::AgentOuterTurnId> {
        let head = self.head.map_or(AgentHead::Root, AgentHead::Node);
        let interrupted = match inference {
            Some(InferenceDispatchRecovery::DispatchUncertain(checkpoint)) => Some(checkpoint),
            _ => self.pending_interrupted_inference(),
        };
        if let Some(checkpoint) = interrupted {
            if !self.inference_checkpoint_allows_interrupted_retry(checkpoint)
                || !self.is_ancestor_head(checkpoint.through, head)
            {
                return None;
            }
            return self.interrupted_inference_outer_turn(checkpoint);
        }
        let source = self
            .inference_dispatches
            .get(self.inference_dispatch_order.last()?)?;
        if self.selected_status_challenge(source, head).is_some() {
            return self.outer_turns.active.clone();
        }
        if self.pending_inference_boundary().is_some() {
            return self.response_continuation_outer_turn();
        }
        // Standalone preflight hides the ordinary boundary. Its source can
        // already own the turn before the first explicit Continue.
        let id = match compaction {
            Some(StandaloneCompactionRecovery::AwaitingCheckpoint {
                transaction_id,
                through,
                ..
            }) => {
                if !self.is_ancestor_head(*through, head) {
                    return None;
                }
                transaction_id
            }
            Some(
                StandaloneCompactionRecovery::Interrupted(started)
                | StandaloneCompactionRecovery::RejectedAwaitingFailure { started, .. }
                | StandaloneCompactionRecovery::AwaitingOutputLengthContinuation { started, .. },
            ) => &started.transaction_id,
            Some(StandaloneCompactionRecovery::AwaitingContextRetreat { failed, .. }) => {
                &failed.transaction_id
            }
            _ => {
                let InferenceDispatchRecovery::ContextRecoveryRequired(checkpoint) = inference?
                else {
                    return None;
                };
                return (&source.checkpoint == checkpoint
                    && source.recovery_disposition.plans_compaction()
                    && self.inference_checkpoint_allows_interrupted_retry(checkpoint)
                    && self.response_continuation_dispatch_is_selected(source))
                .then(|| self.outer_turns.active.clone())
                .flatten();
            }
        };
        self.compaction_source_turn(source, id)
    }

    /// Prove ownership against the original resume watermark, not merely
    /// the current head: a later activation can have its own preflight.
    fn compaction_source_turn(
        &self,
        source: &InferenceDispatchFold,
        id: &tau_proto::CompactionTransactionId,
    ) -> Option<tau_proto::AgentOuterTurnId> {
        let started = &self.compaction_transactions.get(id)?.started;
        let resume = started.resume_through?;
        if !self.is_ancestor_head(resume, self.head.map_or(AgentHead::Root, AgentHead::Node))
            || !self.response_continuation_dispatch_is_selected(source)
            // A completed tool round can start a new reasoning run even
            // when its own length-owned checkpoint cannot be retried.
            || (!source.rearms_output_length
                && !self.inference_checkpoint_allows_interrupted_retry(&source.checkpoint))
        {
            return None;
        }
        let boundary = if source.recovery_disposition.plans_compaction() {
            let prompt = match &started.trigger {
                tau_proto::StandaloneCompactionTrigger::ReactivePreflightFailure {
                    failed_agent_prompt_id,
                    ..
                } => failed_agent_prompt_id,
                _ => self.reactive_compaction_source_prompt(id)?,
            };
            if prompt != &source.checkpoint.agent_prompt_id {
                return None;
            }
            source.checkpoint.through
        } else if source.provider_stop_reason == Some(tau_proto::ProviderStopReason::Continue) {
            AgentHead::Node(source.response_node?)
        } else {
            self.completed_tool_round_head(source)?
        };
        self.is_ancestor_head(boundary, resume)
            .then(|| self.outer_turns.active.clone())
            .flatten()
    }

    /// Return the latest selected challenge's response and reminder nodes.
    /// Only an uncovered reminder still needs branch retirement on navigation.
    #[must_use]
    pub fn selected_status_challenge_branch(&self) -> Option<(NodeId, NodeId)> {
        let source = self
            .inference_dispatches
            .get(self.inference_dispatch_order.last()?)?;
        self.selected_status_challenge(source, AgentHead::Node(self.head?))
    }

    /// The steer owns activation; its challenged source proves turn identity,
    /// even before the first Continue. A CLI SessionNotice alone is ambiguous.
    pub(super) fn selected_status_challenge(
        &self,
        source: &InferenceDispatchFold,
        through: AgentHead,
    ) -> Option<(NodeId, NodeId)> {
        let response = source.response_node?;
        if !source.finished
            || !source.final_status_challenged
            || !self.response_continuation_dispatch_is_selected(source)
            || !self.is_ancestor_head(AgentHead::Node(response), through)
        {
            return None;
        }
        let mut current = through.as_option();
        while let Some(id) = current {
            if id == response {
                break;
            }
            let node = self.node(id)?;
            if is_activating_status_reminder(&node.entry) {
                return Some((response, id));
            }
            current = node.parent_id;
        }
        None
    }

    /// Return the completed response still owed a new sampling. A committed
    /// successor checkpoint claims it even if dispatch subsequently becomes
    /// uncertain; cold restore must never repeat that ambiguous paid request.
    #[must_use]
    pub fn pending_response_continuation(
        &self,
    ) -> Option<&tau_proto::AgentInferenceDispatchStarted> {
        self.pending_response_boundary().map(|(source, _)| source)
    }

    fn pending_response_boundary(
        &self,
    ) -> Option<(&tau_proto::AgentInferenceDispatchStarted, AgentHead)> {
        let (source, through) = self.unclaimed_response()?;
        self.standalone_allows_continuation(source)
            .then_some((&source.checkpoint, through))
    }

    fn unclaimed_response(&self) -> Option<(&InferenceDispatchFold, AgentHead)> {
        let source = self.inference_dispatch_order.iter().rev().find_map(|id| {
            let dispatch = self.inference_dispatches.get(id)?;
            (dispatch.provider_stop_reason == Some(tau_proto::ProviderStopReason::Continue)
                && self.response_continuation_dispatch_is_selected(dispatch))
            .then_some(dispatch)
        })?;
        let through = AgentHead::Node(source.response_node?);
        let claimed = self.inference_dispatches.values().any(|dispatch| {
            dispatch.durable_event_seq.get() > source.durable_event_seq.get()
                && self.is_ancestor_head(through, dispatch.checkpoint.through)
        });
        (!claimed).then_some((source, through))
    }

    /// A terminal preflight failure settles the response it covered, even
    /// if the process stopped before the ordinary idle transition.
    fn failed_preflight_turn(
        &self,
        failed: &tau_proto::AgentStandaloneCompactionFailed,
    ) -> Option<tau_proto::AgentOuterTurnId> {
        // Explicit debt can remain selected across unrelated branch work.
        // For tools or reactive plans only the latest dispatch can own it.
        let source = self
            .unclaimed_response()
            .map(|(source, _)| source)
            .or_else(|| {
                self.inference_dispatches
                    .get(self.inference_dispatch_order.last()?)
            })?;
        let failure = self
            .compaction_transactions
            .get(&failed.transaction_id)?
            .failure_event_seq?;
        if failure.get() <= source.durable_event_seq.get() {
            return None;
        }
        self.compaction_source_turn(source, &failed.transaction_id)
    }

    /// Repair a crash after navigation, a final response or failed preflight
    /// commits but before the continuation's ordinary outer-turn finish.
    #[must_use]
    pub fn response_continuation_finish_repair(&self) -> Option<tau_proto::AgentOuterTurnId> {
        if !self.pending_tool_rounds.is_empty() || self.pending_inference_boundary().is_some() {
            return None;
        }
        // Active standalone recovery hides the ordinary boundary while
        // retaining ownership of the successor, including after tools.
        match self.standalone_compaction_recovery() {
            Some(StandaloneCompactionRecovery::Blocked { failed, .. }) => {
                if let Some(turn) = self.failed_preflight_turn(&failed) {
                    return Some(turn);
                }
            }
            None => {}
            Some(_) => return None,
        }
        if self.abandoned_response_continuation() {
            return self.outer_turns.active.clone();
        }
        self.settled_continuation_successor()?;
        self.response_continuation_outer_turn()
    }

    /// Navigation lost the live queue that would have retired this response.
    /// Only the last checkpoint can prove there is no successor. Canonical
    /// Continue excludes tool calls; a closed aggregate has its own recovery.
    fn abandoned_response_continuation(&self) -> bool {
        let Some(source) = self
            .inference_dispatch_order
            .last()
            .and_then(|id| self.inference_dispatches.get(id))
        else {
            return false;
        };
        source.finished
            && source.provider_stop_reason == Some(tau_proto::ProviderStopReason::Continue)
            && source.response_node.is_some()
            && self.dispatch_belongs_to_open_turn(source)
            && !self.dispatch_is_on_selected_branch(source)
            && self.inference_checkpoint_allows_interrupted_retry(&source.checkpoint)
            && source.recovery_disposition == tau_proto::ContextRecoveryDisposition::None
            && source.output_length_disposition == tau_proto::OutputLengthDisposition::None
            && self.standalone_allows_continuation(source)
    }

    fn settled_continuation_successor(&self) -> Option<&InferenceDispatchFold> {
        let source = self.inference_dispatch_order.iter().find_map(|id| {
            let dispatch = self.inference_dispatches.get(id)?;
            (dispatch.provider_stop_reason == Some(tau_proto::ProviderStopReason::Continue)
                && self.response_continuation_dispatch_is_selected(dispatch))
            .then_some(dispatch)
        })?;
        let source_head = AgentHead::Node(source.response_node?);
        let latest = self.inference_dispatch_order.iter().rev().find_map(|id| {
            let dispatch = self.inference_dispatches.get(id)?;
            (dispatch.checkpoint.operation == tau_proto::PromptOperation::Inference
                && self.is_ancestor_head(source_head, dispatch.checkpoint.through)
                && self.is_ancestor_head(
                    dispatch
                        .response_node
                        .map_or(dispatch.checkpoint.through, AgentHead::Node),
                    self.head.map_or(AgentHead::Root, AgentHead::Node),
                ))
            .then_some(dispatch)
        })?;
        (latest.finished
            && !latest.interrupted_retry
            && !latest.final_status_challenged
            && (latest.cancelled_terminal_head.is_some()
                || matches!(
                    latest.provider_stop_reason,
                    Some(
                        tau_proto::ProviderStopReason::EndTurn
                            | tau_proto::ProviderStopReason::Error
                            | tau_proto::ProviderStopReason::RepetitionDetected
                            | tau_proto::ProviderStopReason::Length
                    )
                ))
            && !latest.rearms_output_length
            && latest.recovery_disposition == tau_proto::ContextRecoveryDisposition::None
            && latest.output_length_disposition == tau_proto::OutputLengthDisposition::None)
            .then_some(latest)
    }

    /// Test selected durable lineage and exact open-turn membership without
    /// depending on runtime state or reconstructing provider messages.
    pub(super) fn response_continuation_dispatch_is_selected(
        &self,
        dispatch: &InferenceDispatchFold,
    ) -> bool {
        self.dispatch_belongs_to_open_turn(dispatch)
            && self.dispatch_is_on_selected_branch(dispatch)
    }

    fn dispatch_belongs_to_open_turn(&self, dispatch: &InferenceDispatchFold) -> bool {
        self.outer_turns.exec_final_finish_owed.is_none()
            && self.outer_turns.active.is_some()
            && dispatch.checkpoint.operation == tau_proto::PromptOperation::Inference
            && self
                .prompt_starts
                .get(&dispatch.checkpoint.agent_prompt_id)
                .is_some_and(|started| started.outer_turn_id == self.outer_turns.active)
    }

    fn dispatch_is_on_selected_branch(&self, dispatch: &InferenceDispatchFold) -> bool {
        self.is_ancestor_head(
            dispatch
                .response_node
                .map_or(dispatch.checkpoint.through, AgentHead::Node),
            self.head.map_or(AgentHead::Root, AgentHead::Node),
        )
    }
}

fn is_activating_status_reminder(entry: &AgentEntry) -> bool {
    let AgentEntry::UserInput {
        submission_source: Some(tau_proto::PromptSubmissionSource::HarnessInternal),
        inference_activation: true,
        items,
        ..
    } = entry
    else {
        return false;
    };
    items.iter().any(|item| {
        matches!(item, ContextItem::Message(message)
        if message.content.iter().any(|part| matches!(part, ContentPart::HarnessInternalText {
            authority: tau_proto::ContextAuthority::System,
            envelope: Some(tau_proto::SemanticEnvelope::StatusReminder),
            ..
        })))
    })
}
