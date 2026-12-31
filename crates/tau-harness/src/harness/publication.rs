//! Owns enqueue-to-commit publication and canonical event persistence.
//!
//! The interception chain remains in `interception`; this module preserves the
//! governed commit ordering from enqueue through persistence and publication.

use tau_proto::{ToolResultPresentation, ToolResultStatus};

use super::codemode_routing::ExecPublication;
use super::prompt_acceptance_timing::{PromptAcceptanceTerminal, PromptAcceptanceTiming};
use super::prompt_materialization_timing::MaterializationStage;
use super::prompt_runtime_state::{
    PendingUncertainSupersession, UncertainInferenceTerminal, UncertainSupersessionPhase,
};
use super::start_coordinator::StartPhase;
use super::*;
use crate::agent::{PendingMessageIdentity, PendingPromptSource, ProviderDispatch};
use crate::debug_log::DebugEventSensitivity;

impl Harness {
    /// Agent id that owns a given in-flight prompt, if any.
    pub(super) fn agent_id_for_prompt(&self, spid: &AgentPromptId) -> Option<AgentId> {
        self.prompt_coordination
            .prompt_runtime
            .agents
            .get(spid)
            .cloned()
    }

    /// Prepare anchors only when the selected branch will receive this result.
    /// Navigation during a foreground call leaves its aggregate attached to
    /// the declaring assistant, not the newly selected branch.
    fn prepare_tool_dedup(
        &mut self,
        cid: &AgentId,
        call_id: &tau_proto::ToolCallId,
    ) -> Option<(&mut ResultDedupMap, &tau_core::AgentTree)> {
        // Stream terminals contain only the new tail, not a repeatable
        // aggregate.
        if self
            .tool_routing
            .tool_runtime
            .output
            .lanes
            .contains_key(call_id)
        {
            return None;
        }
        let agent = self.agent_runtime.agent_registry.agents.get_mut(cid)?;
        let head = agent.identity.head?;
        let tree = self
            .session_runtime
            .agent_store
            .agent(agent.identity.agent_id.as_deref()?)?;
        if tree.pending_tool_call_round_node_id(call_id) != Some(head) {
            return None;
        }

        let map = &mut agent.execution.result_dedup;
        if map.needs_rebuild(Some(head)) {
            let window = tree.active_provider_window(Some(head));
            map.rebuild_from_transcript(
                window.transcript.into_iter().rev(),
                Some(head),
                DEFAULT_THRESHOLD_BYTES,
            );
        }
        // Parallel-round anchors acquire a node only once the aggregate folds.
        map.resolve_pending(|call_id| {
            if tree.pending_terminal_tool_result(call_id).is_some() {
                return None;
            }
            Some(
                tree.terminal_tool_result_node_id(call_id)
                    .filter(|node_id| {
                        tree.active_provider_window_contains(
                            tau_proto::AgentHead::Node(head),
                            tau_proto::AgentHead::Node(*node_id),
                        )
                    }),
            )
        });
        Some((map, tree))
    }

    /// Replace `result.result` with a pointer if a previous tool
    /// result on this agent's branch has the same content.
    /// Mutates `result` in place; the caller publishes the (possibly
    /// modified) value, which is what gets folded into the tree and
    /// what the LLM sees on the next turn.
    pub(super) fn dedup_tool_result(&mut self, cid: &AgentId, result: &mut tau_proto::ToolResult) {
        let Some((map, tree)) = self.prepare_tool_dedup(cid, &result.call_id) else {
            return;
        };
        let fingerprint = fingerprint_value(&result.result);
        if fingerprint.encoded_len < DEFAULT_THRESHOLD_BYTES {
            return;
        }
        let original_call_id = map
            .find_matching(&fingerprint.hash, |node_id, call_id| {
                match node_id {
                    Some(node_id) => tree.terminal_tool_result_at(node_id, call_id),
                    None => tree.pending_terminal_tool_result(call_id),
                }
                .is_some_and(|item| {
                    item.presentation != ToolResultPresentation::NativeCapturedOutput
                        && matches!(item.status, ToolResultStatus::Success)
                        && canonical_value_eq(&item.output.raw, &result.result)
                })
            })
            .cloned();
        if let Some(original_call_id) = original_call_id {
            // Belt-and-suspenders: refuse to point a call at itself.
            // This can't happen in practice — `tool_agents`
            // already drops the call_id between intake and now — but
            // a future change to the tracking map could let a tool
            // result re-enter this path twice, and self-pointing is a
            // worse failure mode than just skipping the dedup.
            if original_call_id == result.call_id {
                return;
            }
            tracing::debug!(
                target: "tau_harness",
                cid = %cid,
                tool = %result.tool_name,
                call_id = %result.call_id,
                points_to = %original_call_id,
                bytes = fingerprint.encoded_len,
                "deduping tool result against earlier identical output"
            );
            result.result = build_pointer_value(&original_call_id, &result.tool_name);
            result.presentation = tau_proto::ToolResultPresentation::HarnessDedupPointer;
        } else {
            map.insert(fingerprint.hash, result.call_id.clone());
        }
    }

    /// Companion to [`Self::dedup_tool_result`] for `ToolError`s.
    /// Same semantics — collapses repeated identical errors (same
    /// message, same `details`) into a pointer back to the first
    /// occurrence on this branch.
    pub(super) fn dedup_tool_error(&mut self, cid: &AgentId, error: &mut tau_proto::ToolError) {
        let Some((map, tree)) = self.prepare_tool_dedup(cid, &error.call_id) else {
            return;
        };
        let fingerprint = fingerprint_error(&error.message, error.details.as_ref());
        if fingerprint.encoded_len < DEFAULT_THRESHOLD_BYTES {
            return;
        }
        let original_call_id = map
            .find_matching(&fingerprint.hash, |node_id, call_id| {
                match node_id {
                    Some(node_id) => tree.terminal_tool_result_at(node_id, call_id),
                    None => tree.pending_terminal_tool_result(call_id),
                }
                .is_some_and(|item| {
                    if item.presentation == ToolResultPresentation::NativeCapturedOutput {
                        return false;
                    }
                    let stored_message = match &item.status {
                        ToolResultStatus::Error { message } => message,
                        ToolResultStatus::Cancelled { reason } => reason,
                        ToolResultStatus::Success => return false,
                    };
                    stored_message == &error.message
                        && match (non_null_details(&item.output.raw), error.details.as_ref()) {
                            (Some(stored), Some(incoming)) => canonical_value_eq(stored, incoming),
                            (None, None) => true,
                            _ => false,
                        }
                })
            })
            .cloned();
        if let Some(original_call_id) = original_call_id {
            if original_call_id == error.call_id {
                return;
            }
            tracing::debug!(
                target: "tau_harness",
                cid = %cid,
                tool = %error.tool_name,
                call_id = %error.call_id,
                points_to = %original_call_id,
                bytes = fingerprint.encoded_len,
                "deduping tool error against earlier identical output"
            );
            error.message = build_pointer_error_message(&original_call_id, &error.tool_name);
            error.details = None;
            error.presentation = tau_proto::ToolResultPresentation::HarnessDedupPointer;
        } else {
            map.insert(fingerprint.hash, error.call_id.clone());
        }
    }

    /// Publishes an event for a specific conversation. The fold uses
    /// the agent's `head` as the explicit parent — no more
    /// `UiNavigateTree` head-bouncing — and the post-commit hook in
    /// [`Harness::commit_event`] keeps `c.head` in sync with the
    /// freshly-folded node.
    ///
    /// This helper is what makes branching prompts work: a user
    /// conversation can keep advancing while a side agent from an
    /// extension grows its own branch off some earlier node;
    /// each side publish brackets its own navigate-then-append.
    pub(crate) fn publish_for_agent(&mut self, cid: &AgentId, event: Event) {
        self.publish_for_agent_from(cid, None, event);
    }

    /// Append a content-free runtime observation without waiting for stable
    /// storage or routing it through interception and subscriber delivery.
    ///
    /// The semantic append still validates and writes one failure-atomic
    /// journal frame synchronously. The caller must perform the runtime
    /// action regardless of that append's result; file-data and directory
    /// synchronization remain asynchronous. The return value reports only
    /// whether this immediate append succeeded.
    pub(crate) fn append_best_effort_observation(
        &mut self,
        cid: &AgentId,
        observation_id: tau_proto::ObservationId,
        event: Event,
    ) -> bool {
        let Some(agent) = self.agent_runtime.agent_registry.agents.get(cid) else {
            return false;
        };
        let Some(agent_id) = agent.identity.agent_id.as_deref() else {
            return false;
        };
        let parent = agent
            .identity
            .head
            .map(tau_core::AgentEventParent::Under)
            .unwrap_or(tau_core::AgentEventParent::Root);
        let result = self
            .session_runtime
            .agent_store
            .append_agent_event_at_with_observation_id(
                agent_id,
                None,
                parent,
                event,
                tau_proto::UnixMicros::now(),
                observation_id,
            );
        let succeeded = result.is_ok();
        if succeeded {
            self.check_history_pin_budget();
        }
        if let Err(error) = result {
            tracing::warn!(
                target: "tau_harness",
                %error,
                "best-effort runtime observation append failed"
            );
        }
        succeeded
    }

    /// Append and time one activation observation with a caller-provided
    /// identity.
    ///
    /// Immediate acceptance allocates that identity here. Queued UI acceptance
    /// reuses the identity retained by its prompt, so each path emits the same
    /// content-free trace exactly once.
    pub(super) fn observe_activation_queued_with_id(
        &mut self,
        cid: &AgentId,
        observation_id: tau_proto::ObservationId,
        kind: tau_proto::ActivationKind,
        source_observation: Option<tau_proto::ObservationId>,
        source_call: Option<tau_proto::ToolCallRef>,
    ) {
        let started = Instant::now();
        let succeeded = self.append_activation_queued(
            cid,
            observation_id,
            kind,
            source_observation,
            source_call,
        );
        tracing::trace!(
            target: "tau_harness::prompt_acceptance",
            stage = "activation_append",
            agent_id = %cid,
            event_class = "agent.activation_queued",
            result_class = if succeeded { "success" } else { "failure" },
            activation_append_us = started.elapsed().as_micros(),
            "content-free prompt acceptance precursor"
        );
    }

    /// Allocate and append one queued-activation observation for a prompt that
    /// can drive inference, preserving any identity assigned at an earlier
    /// acceptance point.
    pub(crate) fn ensure_prompt_activation_observed(
        &mut self,
        cid: &AgentId,
        prompt: &mut PendingPrompt,
    ) {
        if prompt.creates_inference_activation() && prompt.activation_observation.is_none() {
            let observation_id = tau_proto::ObservationId::random();
            self.append_prompt_activation_queued(
                cid,
                observation_id,
                prompt.activation_kind(),
                prompt,
            );
            prompt.activation_observation = Some(observation_id);
        }
    }

    /// Append one already-allocated prompt activation, tracing only direct
    /// authenticated UI prompt acceptance.
    pub(super) fn append_prompt_activation_queued(
        &mut self,
        cid: &AgentId,
        observation_id: tau_proto::ObservationId,
        kind: tau_proto::ActivationKind,
        prompt: &PendingPrompt,
    ) {
        if matches!(
            prompt.submission_source,
            tau_proto::PromptSubmissionSource::HumanUi
        ) && !prompt.is_internal()
            && prompt.initial_prompt_correlation.is_none()
        {
            self.observe_activation_queued_with_id(cid, observation_id, kind, None, None);
        } else {
            self.append_activation_queued(cid, observation_id, kind, None, None);
        }
    }

    /// Append one activation observation whose identity is already retained by
    /// the queued runtime item.
    pub(super) fn append_activation_queued(
        &mut self,
        cid: &AgentId,
        observation_id: tau_proto::ObservationId,
        kind: tau_proto::ActivationKind,
        source_observation: Option<tau_proto::ObservationId>,
        source_call: Option<tau_proto::ToolCallRef>,
    ) -> bool {
        self.append_best_effort_observation(
            cid,
            observation_id,
            Event::AgentActivationQueued(tau_proto::AgentActivationQueued {
                kind,
                source_observation,
                source_call,
            }),
        )
    }

    /// Preallocate a canonical terminal identity and submit its classification
    /// without making either journal append control terminal publication.
    pub(super) fn observe_tool_terminal(
        &mut self,
        cid: &AgentId,
        call_id: &ToolCallId,
        cause: tau_proto::ToolTerminalCause,
    ) -> Option<tau_proto::ObservationId> {
        self.clear_tool_runtime_reminders(call_id);
        // A real terminal supersedes pending verification, without waiting for
        // its I/O or permitting its late completion to become another terminal.
        self.tool_routing.tool_runtime.images.cancel(call_id);
        if let Some(terminal) = self
            .tool_routing
            .tool_runtime
            .pending_terminal_observations
            .get(call_id)
            .filter(|terminal| terminal.cause == cause || !terminal.append_rejected)
        {
            return Some(terminal.observation_id);
        }
        let call = self.wait_tool_call_ref(cid, call_id)?;
        let terminal = tau_proto::ObservationId::random();
        self.tool_routing
            .tool_runtime
            .pending_terminal_observations
            .insert(
                call_id.clone(),
                PendingTerminalObservation {
                    observation_id: terminal,
                    cause: cause.clone(),
                    append_rejected: false,
                },
            );
        self.append_best_effort_observation(
            cid,
            tau_proto::ObservationId::random(),
            Event::AgentToolTerminalClassified(tau_proto::AgentToolTerminalClassified {
                call,
                terminal,
                cause,
            }),
        );
        Some(terminal)
    }

    /// Resolve a declared call to its exact persisted declaration occurrence.
    pub(super) fn persisted_tool_call_ref(
        &self,
        cid: &AgentId,
        call_id: &ToolCallId,
    ) -> Option<tau_proto::ToolCallRef> {
        let agent_id = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)?
            .identity
            .agent_id
            .as_deref()?;
        self.session_runtime
            .agent_store
            .loaded_tool_declaration_ref(&AgentId::parse(agent_id).ok()?, call_id)
    }

    /// Publish one terminal result for post-commit runtime settlement.
    pub(super) fn publish_terminal_tool_result(
        &mut self,
        cid: Option<&AgentId>,
        source: Option<&tau_proto::ConnectionId>,
        result: ToolResult,
    ) {
        self.publish_terminal_tool_result_inner(cid, source, result, false, None);
    }

    /// Publish one harness-owned result while retaining its exact durable
    /// terminal across append rejection.
    pub(super) fn publish_harness_owned_terminal_tool_result(
        &mut self,
        cid: Option<&AgentId>,
        source: Option<&tau_proto::ConnectionId>,
        result: ToolResult,
    ) {
        self.publish_terminal_tool_result_inner(cid, source, result, true, None);
    }

    pub(super) fn publish_terminal_tool_result_inner(
        &mut self,
        cid: Option<&AgentId>,
        source: Option<&tau_proto::ConnectionId>,
        result: ToolResult,
        retain_rejected: bool,
        finish: Option<exec_final::StagedFinish>,
    ) {
        if result.kind == ToolResultKind::Final
            && self
                .tool_routing
                .tool_runtime
                .tool_turn
                .background_selected(&result.call_id)
        {
            self.handle_background_tool_result_inner(
                source.unwrap_or(crate::harness::harness_connection_id()),
                result,
                BackgroundCompletionPromptMode::QueueAndAdvance,
            );
            return;
        }
        if result.kind == ToolResultKind::Final
            && let Some(cid) = cid
            && self.tool_terminal_has_open_durable_owner(cid, &result.call_id)
        {
            self.observe_tool_terminal(
                cid,
                &result.call_id,
                tau_proto::ToolTerminalCause::Completed,
            );
        }
        match cid {
            Some(cid) if self.tool_terminal_has_open_durable_owner(cid, &result.call_id) => {
                if retain_rejected {
                    let call_id = result.call_id.clone();
                    self.publish_event_for_agent_with_completion(
                        cid,
                        source,
                        Event::ProviderToolResult(result),
                        Some(AgentPublishCompletion::ToolTerminal { finish, call_id }),
                        false,
                    );
                } else {
                    self.publish_for_agent_from(cid, source, Event::ProviderToolResult(result));
                }
            }
            Some(cid) => {
                self.tool_routing
                    .tool_runtime
                    .tool_agents
                    .entry(result.call_id.clone())
                    .or_insert_with(|| cid.clone());
                let source = self.resolved_publish_source(source);
                self.enqueue_publish(
                    source.as_ref(),
                    Event::ProviderToolResult(result.clone()),
                    false,
                    false,
                    None,
                );
            }
            None => {
                let source = self.resolved_publish_source(source);
                self.enqueue_publish(
                    source.as_ref(),
                    Event::ProviderToolResult(result.clone()),
                    false,
                    false,
                    None,
                );
            }
        }
    }

    /// Publish one terminal error for post-commit runtime settlement.
    pub(super) fn publish_terminal_tool_error(
        &mut self,
        cid: Option<&AgentId>,
        source: Option<&tau_proto::ConnectionId>,
        error: ToolError,
    ) {
        self.publish_terminal_tool_error_with_cause(
            cid,
            source,
            error,
            tau_proto::ToolTerminalCause::ToolError,
        )
    }

    /// Publish one terminal error with an explicit runtime classification.
    pub(super) fn publish_terminal_tool_error_with_cause(
        &mut self,
        cid: Option<&AgentId>,
        source: Option<&tau_proto::ConnectionId>,
        error: ToolError,
        cause: tau_proto::ToolTerminalCause,
    ) {
        self.publish_terminal_tool_error_with_cause_inner(cid, source, error, cause, false);
    }

    /// Publish one harness-owned error while retaining its exact durable
    /// terminal across append rejection.
    pub(super) fn publish_harness_owned_terminal_tool_error(
        &mut self,
        cid: Option<&AgentId>,
        source: Option<&tau_proto::ConnectionId>,
        error: ToolError,
    ) {
        self.publish_terminal_tool_error_with_cause_inner(
            cid,
            source,
            error,
            tau_proto::ToolTerminalCause::ToolError,
            true,
        );
    }

    fn publish_terminal_tool_error_with_cause_inner(
        &mut self,
        cid: Option<&AgentId>,
        source: Option<&tau_proto::ConnectionId>,
        error: ToolError,
        cause: tau_proto::ToolTerminalCause,
        retain_rejected: bool,
    ) {
        if self
            .tool_routing
            .tool_runtime
            .tool_turn
            .background_selected(&error.call_id)
        {
            self.handle_background_tool_error_inner(
                source,
                error,
                BackgroundCompletionPromptMode::QueueAndAdvance,
                cause,
            );
            return;
        }
        if let Some(cid) = cid
            && self.tool_terminal_has_open_durable_owner(cid, &error.call_id)
        {
            self.observe_tool_terminal(cid, &error.call_id, cause);
        }
        match cid {
            Some(cid) if self.tool_terminal_has_open_durable_owner(cid, &error.call_id) => {
                if retain_rejected {
                    let call_id = error.call_id.clone();
                    self.publish_event_for_agent_with_completion(
                        cid,
                        source,
                        Event::ProviderToolError(error),
                        Some(AgentPublishCompletion::ToolTerminal {
                            finish: None,
                            call_id,
                        }),
                        false,
                    );
                } else {
                    self.publish_for_agent_from(cid, source, Event::ProviderToolError(error));
                }
            }
            Some(cid) => {
                self.tool_routing
                    .tool_runtime
                    .tool_agents
                    .entry(error.call_id.clone())
                    .or_insert_with(|| cid.clone());
                let source = self.resolved_publish_source(source);
                self.enqueue_publish(
                    source.as_ref(),
                    Event::ProviderToolError(error),
                    false,
                    false,
                    None,
                );
            }
            None => {
                let source = self.resolved_publish_source(source);
                self.enqueue_publish(
                    source.as_ref(),
                    Event::ProviderToolError(error),
                    false,
                    false,
                    None,
                );
            }
        }
    }

    /// A receive callback can publish immediately while the cancellation
    /// queued behind that receive still owns the foreground terminal.
    pub(super) fn has_deferred_tool_cancellation(
        &self,
        cid: &AgentId,
        call_id: &ToolCallId,
    ) -> bool {
        self.runtime_io
            .publication
            .deferred
            .iter()
            .any(|p| p.is_cancellation_for(cid, call_id))
            && self.tool_terminal_has_open_durable_owner(cid, call_id)
    }

    /// Return whether `call_id` has an unresolved durable tool-call node owned
    /// by `cid`.
    pub(crate) fn tool_terminal_has_open_durable_owner(
        &self,
        cid: &AgentId,
        call_id: &ToolCallId,
    ) -> bool {
        self.agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| agent.identity.agent_id.as_deref())
            .and_then(|agent_id| self.session_runtime.agent_store.agent(agent_id))
            .is_some_and(|tree| {
                tree.unresolved_foreground_tool_calls()
                    .iter()
                    .any(|call| &call.call_id == call_id)
            })
    }

    /// Like [`publish_for_agent`] but lets the caller record source metadata on
    /// the persisted record. Peer reports retain their authenticated extension
    /// source; derived canonical terminal facts use the harness source. The
    /// snap-to-`cid`-head step keeps cross-conversation tool activity from
    /// folding onto the wrong tree branch — without it, a sibling side conv
    /// that just navigated `tree.head` would steal the parent of the next
    /// tree-folding event.
    pub(super) fn publish_for_agent_from(
        &mut self,
        cid: &AgentId,
        source: Option<&tau_proto::ConnectionId>,
        event: Event,
    ) {
        // Stamp the publish with `cid`. The fold reads the
        // agent's `head` as the explicit parent node in
        // `commit_event`, so cross-conversation publishes no longer
        // need a `UiNavigateTree` round-trip to bounce the global
        // write cursor. After the commit, the post-commit hook
        // also syncs `c.head` automatically — the trailing
        // read-tree-and-update idiom is gone entirely.
        //
        // Re-stamp tool events with the owning agent's
        // originator so subscribers can tell main-agent tool
        // activity from sub-agent tool activity without having to
        // map `call_id` back to a conversation themselves. Construction
        // sites can leave `originator` as the default — this is the
        // single point of truth.
        let event = if let Some(originator) = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .map(|c| c.identity.originator.clone())
        {
            stamp_tool_event_originator(event, originator)
        } else {
            event
        };
        self.publish_event_for_agent(cid, source, event);
    }

    /// Publishes an event to both the event bus and the event log.
    /// Convenience wrapper that uses the event's default persistence metadata
    /// and never marks the publish as `must_pass`.
    pub(crate) fn publish_event(&mut self, source: Option<&tau_proto::ConnectionId>, event: Event) {
        let source = self.resolved_publish_source(source);
        let persist = event.defaults_to_persist();
        self.enqueue_publish(source.as_ref(), event, persist, false, None);
    }

    /// Publish one event with exact harness-owned diagnostic sensitivity.
    pub(super) fn publish_event_with_debug_sensitivity(
        &mut self,
        source: Option<&tau_proto::ConnectionId>,
        event: Event,
        debug_sensitivity: DebugEventSensitivity,
    ) {
        let source = self.resolved_publish_source(source);
        let persist = event.defaults_to_persist();
        self.enqueue_publish_with_debug_sensitivity(
            source.as_ref(),
            event,
            persist,
            false,
            None,
            debug_sensitivity,
        );
    }

    pub(super) fn resolved_publish_source(
        &self,
        source: Option<&tau_proto::ConnectionId>,
    ) -> Option<ConnectionId> {
        source
            .cloned()
            .or_else(|| self.runtime_io.publication.derived_source.clone())
    }

    pub(super) fn mint_agent_runtime_incarnation(&mut self) -> u64 {
        let incarnation = self.agent_runtime.agent_registry.next_runtime_incarnation;
        self.agent_runtime.agent_registry.next_runtime_incarnation = self
            .agent_runtime
            .agent_registry
            .next_runtime_incarnation
            .checked_add(1)
            .expect("agent runtime incarnation space exhausted");
        incarnation
    }

    pub(super) fn with_derived_publish_source<T>(
        &mut self,
        source: Option<ConnectionId>,
        body: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let previous_source = self.runtime_io.publication.derived_source.clone();
        if source.is_some() {
            self.runtime_io.publication.derived_source = source;
        }
        let output = body(self);
        self.runtime_io.publication.derived_source = previous_source;
        output
    }

    /// Like [`Harness::publish_event`] but tags the publish with the
    /// originating agent. After the event commits, the
    /// harness syncs that agent's cached `head` to the
    /// freshly-folded `tree.head()` — so callers don't need to read
    /// the tree themselves (which would race the interception chain
    /// when a publish parks).
    pub(super) fn publish_event_for_agent(
        &mut self,
        cid: &AgentId,
        source: Option<&tau_proto::ConnectionId>,
        event: Event,
    ) {
        self.publish_event_for_agent_with_completion(cid, source, event, None, false);
    }

    pub(super) fn publish_event_for_agent_with_completion(
        &mut self,
        cid: &AgentId,
        source: Option<&tau_proto::ConnectionId>,
        mut event: Event,
        completion: Option<AgentPublishCompletion>,
        notify_watchers: bool,
    ) {
        if self.prepare_tool_output_terminal(cid, source, &mut event, &completion, notify_watchers)
        {
            return;
        }
        self.publish_event_for_agent_inner(
            cid,
            source,
            event,
            completion,
            notify_watchers,
            None,
            None,
            None,
        );
    }

    /// Publish direct prompt provenance with its original response baseline.
    pub(super) fn publish_prompt_with_response_baseline(
        &mut self,
        cid: &AgentId,
        event: Event,
        completion: Option<AgentPublishCompletion>,
        notify_watchers: bool,
        baseline: Option<u64>,
        tool_prompt: Option<crate::agent::ToolPromptProvenance>,
    ) {
        self.publish_event_for_agent_inner(
            cid,
            None,
            event,
            completion,
            notify_watchers,
            None,
            baseline,
            tool_prompt,
        );
    }

    /// Publish the exact initial startup prompt with its one-event outcome
    /// owner.
    pub(super) fn publish_event_for_agent_with_start_owner(
        &mut self,
        cid: &AgentId,
        event: Event,
        notify_watchers: bool,
        owner: StartPhaseOwner,
    ) {
        let persist = event.defaults_to_persist();
        let agent_id = self.agent_id_for_event(&event);
        let sync = Some(ConversationHeadSync {
            tool_prompt: None,
            user_response_baseline: None,
            cid: cid.clone(),
            agent_id,
            session_generation: self.session_runtime.current_session_generation,
            fold_parent: None,
            suppress_activation_dispatch: false,
            continuation: None,
            notify_watchers,
        });
        self.enqueue_publish_with_start_owner(None, event, persist, false, sync, owner);
    }

    /// Publish one eligible UI prompt while retaining its aggregate timing.
    pub(super) fn publish_event_for_agent_with_prompt_acceptance(
        &mut self,
        cid: &AgentId,
        event: Event,
        completion: Option<AgentPublishCompletion>,
        prompt_acceptance: PromptAcceptanceTiming,
        notify_watchers: bool,
        user_response_baseline: Option<u64>,
    ) {
        self.publish_event_for_agent_inner(
            cid,
            None,
            event,
            completion,
            notify_watchers,
            Some(prompt_acceptance),
            user_response_baseline,
            None,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn publish_event_for_agent_inner(
        &mut self,
        cid: &AgentId,
        source: Option<&tau_proto::ConnectionId>,
        event: Event,
        completion: Option<AgentPublishCompletion>,
        notify_watchers: bool,
        prompt_acceptance: Option<PromptAcceptanceTiming>,
        user_response_baseline: Option<u64>,
        tool_prompt: Option<crate::agent::ToolPromptProvenance>,
    ) {
        if let Event::ProviderResponseFinished(finished) = &event
            && (matches!(
                finished.stop_reason,
                tau_proto::ProviderStopReason::Error
                    | tau_proto::ProviderStopReason::RepetitionDetected
            ) || finished.failure_kind.is_some()
                || finished.error.is_some())
            && let Some(correlation) = self
                .prompt_coordination
                .prompt_runtime
                .pending_initial_correlations
                .remove(cid)
        {
            self.publish_initial_prompt_failed(
                correlation,
                tau_proto::AgentPromptFailureStage::Submission,
                "failed to materialize initial prompt",
            );
        }
        if !self.agent_runtime.agent_registry.agents.contains_key(cid) {
            // The conversation was torn down between when the
            // caller looked it up and now (e.g. side conv that
            // raced its own teardown with a late tool result).
            // Fall back to a plain publish so the event still
            // reaches the bus / log; we just can't stamp a parent
            // for it.
            tracing::warn!(
                target: "tau_harness",
                event = %event.name(),
                cid = %cid,
                "publish_event_for_agent called with unknown cid; \
                 publishing without parent stamp",
            );
            self.publish_event(source, event);
            return;
        }
        let mut persist = event.defaults_to_persist();
        // Accounting lifecycle facts are harness-authored authority. Do not
        // inherit the peer/provider source of the publication whose
        // post-commit continuation generated them.
        let source = if matches!(
            event,
            Event::AgentOuterTurnStarted(_)
                | Event::AgentOuterTurnFinished(_)
                | Event::AgentExecFinal(_)
        ) {
            None
        } else {
            self.resolved_publish_source(source)
        };
        let agent_id = self.agent_id_for_event(&event).or_else(|| {
            self.agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .and_then(|conv| conv.identity.agent_id.clone())
        });
        let must_pass = matches!(
            completion,
            Some(
                AgentPublishCompletion::GatedFinal { .. }
                    | AgentPublishCompletion::InitialPromptSubmission { .. }
            )
        ) || matches!(
            &event,
            Event::AgentManualCompactionRequested(request)
                if request.is_ui_request()
        );
        let suppress_activation_dispatch = completion.as_ref().is_some_and(|completion| {
            !matches!(
                completion,
                AgentPublishCompletion::InitialPromptSubmission { .. }
                    | AgentPublishCompletion::SubmittedPrompt { .. }
                    | AgentPublishCompletion::UncertainSupersession { .. }
                    | AgentPublishCompletion::OrdinarySteer { .. }
            )
        });
        let prompt_id = match &event {
            Event::ProviderResponseFinished(response) => Some(&response.agent_prompt_id),
            Event::AgentPromptTerminated(terminated) => Some(&terminated.agent_prompt_id),
            _ => None,
        };
        let fold_parent = completion
            .as_ref()
            .and_then(|completion| match completion {
                // A failure closes the original dispatch even if the user
                // navigated away before its provider reported the outcome.
                AgentPublishCompletion::ProviderAttemptFailed { agent_prompt_id } => {
                    let id = agent_id.as_ref()?;
                    self.session_runtime
                        .agent_store
                        .agent(id.as_str())?
                        .unresolved_inference_through(agent_prompt_id)
                        .map(tau_core::AgentEventParent::from_head)
                }
                AgentPublishCompletion::OutputLengthSteer { batch_parent, .. } => {
                    Some(tau_core::AgentEventParent::from_head(*batch_parent))
                }
                AgentPublishCompletion::ReactiveContextRecoveryStart { checkpoint, .. } => {
                    let active_head = match &event {
                        Event::AgentStandaloneCompactionStarted(started) => {
                            started.resume_through.unwrap_or(checkpoint.through)
                        }
                        _ => checkpoint.through,
                    };
                    Some(tau_core::AgentEventParent::from_head(active_head))
                }
                AgentPublishCompletion::OwedCompactionFact { batch_parent, .. } => {
                    Some(tau_core::AgentEventParent::from_head(*batch_parent))
                }
                _ => None,
            })
            .or_else(|| {
                prompt_id
                    .and_then(|prompt_id| {
                        self.agent_runtime
                            .agent_registry
                            .agents
                            .get(cid)
                            .and_then(|agent| agent.identity.agent_id.as_deref())
                            .and_then(|agent_id| self.session_runtime.agent_store.agent(agent_id))
                            .and_then(|tree| {
                                tree.marked_inference_through(prompt_id).or_else(|| {
                                    let Event::AgentPromptTerminated(terminal) = &event else {
                                        return None;
                                    };
                                    if terminal.reason == AgentPromptTerminationReason::Canceled
                                        && terminal.automatic_compaction_decision.is_none()
                                        && let Some(parent) =
                                            tree.unstarted_compaction_inference_through(prompt_id)
                                    {
                                        return Some(parent);
                                    }
                                    tree.provider_retry_checkpoint(prompt_id)
                                        .map(|checkpoint| checkpoint.through)
                                })
                            })
                    })
                    .map(tau_core::AgentEventParent::from_head)
            });
        persist |= matches!(event, Event::AgentPromptTerminated(_)) && fold_parent.is_some();
        let debug_sensitivity = completion
            .as_ref()
            .and_then(|completion| match completion {
                AgentPublishCompletion::InitialPromptSubmission { correlation }
                    if correlation.bootstrap_prompt =>
                {
                    Some(DebugEventSensitivity::BootstrapPrompt)
                }
                _ => None,
            })
            .unwrap_or_default();
        let sync = Some(ConversationHeadSync {
            tool_prompt,
            user_response_baseline,
            cid: cid.clone(),
            agent_id,
            session_generation: self.session_runtime.current_session_generation,
            fold_parent,
            suppress_activation_dispatch,
            continuation: completion
                .map(Box::new)
                .map(PostCommitContinuation::AgentPublish)
                .or_else(|| {
                    self.runtime_io
                        .codemode
                        .is_reset_notice(cid, &event)
                        .then_some(PostCommitContinuation::ExecReset)
                }),
            notify_watchers,
        });
        if let Some(prompt_acceptance) = prompt_acceptance {
            self.enqueue_publish_with_prompt_acceptance(
                source.as_ref(),
                event,
                persist,
                must_pass,
                sync,
                prompt_acceptance,
            );
        } else {
            self.enqueue_publish_with_debug_sensitivity(
                source.as_ref(),
                event,
                persist,
                must_pass,
                sync,
                debug_sensitivity,
            );
        }
    }

    /// Updates runtime prompt-route bookkeeping from the compact durable owner.
    pub(super) fn note_agent_prompt_started(&mut self, prompt: &tau_proto::AgentPromptStarted) {
        if let Some(cid) = self
            .prompt_coordination
            .prompt_runtime
            .agents
            .get(&prompt.agent_prompt_id)
            .cloned()
        {
            if self
                .prompt_coordination
                .prompt_runtime
                .pending_initial_correlations
                .get(&cid)
                .is_some_and(|correlation| {
                    prompt.ctx_id.as_deref() == Some(correlation.ctx_id.as_str())
                })
            {
                self.prompt_coordination
                    .prompt_runtime
                    .pending_initial_correlations
                    .remove(&cid);
            }
            if let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
                conv.dispatch.last_prompt_id = Some(prompt.agent_prompt_id.clone());
            }
        }
    }

    /// Record ownership and timing only after directed provider delivery
    /// succeeds.
    pub(super) fn track_provider_prompt_request(
        &mut self,
        event: &Event,
        provider_connection_id: tau_proto::ConnectionId,
        dispatched_at: Instant,
    ) {
        let Some(prompt) = (match event {
            Event::AgentPromptCreated(prompt) => Some(prompt),
            _ => None,
        }) else {
            return;
        };
        let agent_prompt_id = &prompt.agent_prompt_id;
        if let Some(cid) = self.agent_id_for_prompt(agent_prompt_id)
            && let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid)
        {
            ProviderDispatch::record(
                &mut agent.dispatch.last_provider_dispatch,
                agent_prompt_id.clone(),
                dispatched_at,
            );
        }
        if prompt.operation == tau_proto::PromptOperation::StandaloneCompaction
            && let Some(cid) = self.agent_id_for_prompt(agent_prompt_id)
        {
            let state = &mut self.prompt_coordination.provider_admission;
            if let Some(retry) = state.retries.remove(&cid) {
                state.deadlines.remove(&(retry.due, cid));
                self.prompt_coordination
                    .standalone_accounting
                    .highest_retry_attempt
                    .insert(
                        agent_prompt_id.clone(),
                        u32::try_from(retry.failed.retry.failed_attempts)
                            .expect("standalone attempt is bounded"),
                    );
            }
        }
        let model = &prompt.model;
        let rates = self
            .provider_runtime
            .models_by_extension
            .get(&provider_connection_id)
            .and_then(|models| {
                models
                    .iter()
                    .rfind(|candidate| candidate.id == *model)
                    .map(ProviderModelInfo::estimated_api_cost_rates)
            })
            .unwrap_or_else(|| {
                tracing::warn!(
                    target: "tau_harness",
                    %provider_connection_id,
                    %model,
                    %agent_prompt_id,
                    "successful provider route has no matching pricing snapshot; \
                     using estimated API cost fallback"
                );
                tau_proto::ESTIMATED_API_COST_FALLBACK
            });
        self.provider_runtime
            .pending_prompts
            .insert(agent_prompt_id.clone(), provider_connection_id);
        self.prompt_coordination
            .prompt_runtime
            .estimated_cost_rates
            .insert(agent_prompt_id.clone(), rates);
        if prompt.operation == tau_proto::PromptOperation::StandaloneCompaction
            && let Some(cid) = self
                .prompt_coordination
                .prompt_runtime
                .agents
                .get(agent_prompt_id)
                .cloned()
            && let Some(transaction_id) = self
                .agent_runtime
                .agent_registry
                .agents
                .get(&cid)
                .and_then(|agent| match &agent.dispatch.activation_dispatch {
                    path_crate_agent::ActivationDispatchState::Running {
                        id,
                        active_attempt_id: compact_prompt_id,
                        ..
                    } if compact_prompt_id == agent_prompt_id => Some(id.clone()),
                    _ => None,
                })
        {
            self.prompt_coordination
                .standalone_accounting
                .owners
                .insert(
                    agent_prompt_id.clone(),
                    StandaloneExecutionAccountingOwner {
                        context_recipe_tokens: super::compaction_effectiveness::recipe_tokens(
                            prompt,
                        ),
                        session_id: prompt.session_id.clone(),
                        agent_id: prompt.agent_id.clone(),
                        cid,
                        transaction_id,
                        model: prompt.model.clone(),
                        estimated_cost_rates: rates,
                    },
                );
        }
    }

    /// Idempotently disposes runtime state allocated while materializing a
    /// prompt that will never reach a provider.
    pub(super) fn dispose_prompt_dispatch_bookkeeping(
        &mut self,
        agent_prompt_id: &AgentPromptId,
    ) -> Option<AgentId> {
        self.dispose_undelivered_prompt(agent_prompt_id, false)
    }

    /// Undo the unsent attempt without dropping an exact cancellation owner
    /// that must arbitrate an already selected recovery terminal.
    pub(super) fn dispose_undelivered_prompt(
        &mut self,
        agent_prompt_id: &AgentPromptId,
        retain_cancel_owner: bool,
    ) -> Option<AgentId> {
        self.release_provider_attempt_tracking(agent_prompt_id);
        self.prompt_coordination
            .prompt_runtime
            .pending_dispatches
            .remove(agent_prompt_id);
        self.provider_runtime
            .cache_residency
            .drop_prompt(agent_prompt_id);
        let cid = self
            .prompt_coordination
            .prompt_runtime
            .agents
            .remove(agent_prompt_id.as_str());
        self.provider_runtime
            .pending_prompts
            .remove(agent_prompt_id);
        let operation = self
            .prompt_coordination
            .prompt_runtime
            .operations
            .remove(agent_prompt_id);
        self.prompt_coordination
            .prompt_runtime
            .context_limits
            .remove(agent_prompt_id);
        self.prompt_coordination
            .prompt_runtime
            .context_size_alerts
            .remove(agent_prompt_id);
        self.prompt_coordination
            .prompt_runtime
            .compaction_policies
            .remove(agent_prompt_id);
        self.prompt_coordination
            .prompt_runtime
            .estimated_cost_rates
            .remove(agent_prompt_id);
        self.clear_prompt_tool_snapshot(agent_prompt_id);
        let model = self
            .prompt_coordination
            .prompt_runtime
            .models
            .remove(agent_prompt_id);
        if operation.map(|operation| operation.0)
            != Some(tau_proto::PromptOperation::StandaloneCompaction)
            && let Some(model) = model
        {
            self.session_runtime
                .current_session_state
                .token_usage
                .total
                .requests = self
                .session_runtime
                .current_session_state
                .token_usage
                .total
                .requests
                .saturating_sub(1);
            if let Some(counts) = self
                .session_runtime
                .current_session_state
                .token_usage
                .by_model
                .get_mut(&model)
            {
                counts.requests = counts.requests.saturating_sub(1);
            }
        }
        if !retain_cancel_owner
            && let Some(cid) = cid.as_ref()
            && let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(cid)
        {
            if conv.dispatch.in_flight_prompt.as_ref() == Some(agent_prompt_id) {
                conv.dispatch.in_flight_prompt = None;
                conv.turn.turn_state = AgentTurnState::Idle;
            }
            if conv.dispatch.last_prompt_id.as_ref() == Some(agent_prompt_id) {
                conv.dispatch.last_prompt_id = None;
            }
        }
        cid
    }

    /// Preserve an exact output-length successor's existing Thinking projection
    /// while failed-route cleanup transfers settlement to its local terminal.
    pub(super) fn failed_route_output_length_thinking(
        &self,
        cid: &AgentId,
        agent_prompt_id: &AgentPromptId,
    ) -> Option<AgentTurnState> {
        let agent = self.agent_runtime.agent_registry.agents.get(cid)?;
        match (
            &agent.dispatch.in_flight_prompt,
            &agent.turn.output_length_continuation,
            &agent.dispatch.activation_dispatch,
            &agent.turn.turn_state,
        ) {
            (
                Some(in_flight_prompt),
                path_crate_agent::OutputLengthContinuationState::Active(continuation),
                path_crate_agent::ActivationDispatchState::DispatchUncertain {
                    agent_prompt_id: dispatch_prompt_id,
                    ..
                },
                AgentTurnState::AgentThinking {
                    agent_prompt_id: thinking_prompt_id,
                },
            ) if in_flight_prompt == agent_prompt_id
                && continuation.plan.agent_prompt_id == *agent_prompt_id
                && dispatch_prompt_id == agent_prompt_id
                && thinking_prompt_id == agent_prompt_id =>
            {
                Some(agent.turn.turn_state.clone())
            }
            _ => None,
        }
    }

    pub(super) fn recover_failed_provider_prompt_route(
        &mut self,
        event: &Event,
        provider_connection_id: &tau_proto::ConnectionId,
        reason: &str,
    ) {
        let Event::AgentPromptCreated(prompt) = event else {
            return;
        };
        let started = tau_proto::AgentPromptStarted::from(prompt);
        self.recover_failed_provider_prompt_route_metadata(
            &started,
            provider_connection_id,
            reason,
        );
    }

    fn recover_failed_provider_prompt_route_metadata(
        &mut self,
        prompt: &tau_proto::AgentPromptStarted,
        provider_connection_id: &tau_proto::ConnectionId,
        reason: &str,
    ) {
        let agent_prompt_id = prompt.agent_prompt_id.clone();
        let cid = self
            .prompt_coordination
            .prompt_runtime
            .agents
            .get(&agent_prompt_id)
            .cloned();
        let preserved_turn_state = cid
            .as_ref()
            .and_then(|cid| self.failed_route_output_length_thinking(cid, &agent_prompt_id));
        let failed_compaction = cid.as_ref().and_then(|cid| {
            self.agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .and_then(|agent| match &agent.dispatch.activation_dispatch {
                    path_crate_agent::ActivationDispatchState::Running {
                        id,
                        cut,
                        resume_through,
                        active_attempt_id: prompt_id,
                        ..
                    } if prompt_id == &agent_prompt_id => {
                        Some((cid.clone(), id.clone(), *cut, *resume_through))
                    }
                    _ => None,
                })
        });
        self.remember_ephemeral_provider_prompt(&agent_prompt_id);
        self.dispose_prompt_dispatch_bookkeeping(&agent_prompt_id);
        self.emit_harness_failure(&format!(
            "provider prompt route failed for `{agent_prompt_id}` via `{provider_connection_id}`: {reason}"
        ));
        if let Some((cid, transaction_id, cut, resume_through)) = failed_compaction {
            self.publish_event_for_agent_with_completion(
                &cid,
                None,
                Event::AgentStandaloneCompactionFailed(
                    tau_proto::AgentStandaloneCompactionFailed {
                        agent_id: prompt.agent_id.clone(),
                        transaction_id,
                        cut,
                        reason: tau_proto::StandaloneCompactionFailureReason::RouteFailed,
                        resume_through,
                        context_retreat: None,
                        output_length_continuation: None,
                        error_category: None,
                        incomplete_response: None,
                    },
                ),
                Some(AgentPublishCompletion::LocalDispatchFailure {
                    agent_prompt_id,
                    abandoned_retry: false,
                }),
                false,
            );
            return;
        };
        if let Some(cid) = cid {
            if self
                .agent_runtime
                .agent_registry
                .agents
                .get(&cid)
                .is_some_and(|agent| {
                    matches!(
                        agent.dispatch.activation_dispatch,
                        crate::agent::ActivationDispatchState::DispatchUncertain { .. }
                    )
                })
            {
                if let Some(turn_state) = preserved_turn_state
                    && let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid)
                {
                    agent.turn.turn_state = turn_state;
                }
                self.terminalize_undelivered_owned_dispatch(
                    &cid,
                    format!("provider prompt was not sent: {reason}"),
                    None,
                );
            } else {
                self.set_agent_turn_state(&cid, AgentTurnState::Idle);
                self.try_advance_queue();
            }
        } else {
            self.try_advance_queue();
        }
    }

    /// Navigation can return to the original branch while a synthetic step
    /// still owns the reservation. Only that exact write may advance it.
    pub(super) fn has_retained_output_length_repair(&self, cid: &AgentId) -> bool {
        self.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .get(cid)
            .is_some_and(|entry| {
                matches!(
                    entry.completion,
                    AgentPublishCompletion::OutputLengthDormantRepair { .. }
                )
            })
    }

    /// A retained dormant failure owns the exact pre-start successor even
    /// after navigation back to its original branch.
    pub(super) fn dormant_repair_owns_prompt(&self, cid: &AgentId, prompt: &AgentPromptId) -> bool {
        let Some(agent) = self.agent_runtime.agent_registry.agents.get(cid) else {
            return false;
        };
        if !matches!(
            &agent.turn.output_length_continuation,
            path_crate_agent::OutputLengthContinuationState::Active(owner)
                if owner.plan.agent_prompt_id == *prompt
        ) {
            return false;
        }
        if self.has_retained_output_length_repair(cid) {
            return true;
        }
        let repair = agent
            .identity
            .agent_id
            .as_deref()
            .and_then(|id| self.session_runtime.agent_store.agent(id))
            .and_then(tau_core::AgentTree::output_length_dormant_repair);
        matches!(repair, Some(tau_core::OutputLengthDormantRepair::Terminal { owner, .. })
            if owner.agent_prompt_id == *prompt)
    }

    pub(super) fn prompt_dispatch_runtime_matches(
        &self,
        sync: &ConversationHeadSync,
        continuation: &PromptDispatchAuthority,
        require_compact_fact: bool,
    ) -> bool {
        if sync.session_generation != self.session_runtime.current_session_generation
            || continuation.started.session_id != self.session_runtime.current_session_id
            || !self
                .prompt_coordination
                .prompt_runtime
                .pending_dispatches
                .contains(&continuation.started.agent_prompt_id)
            || self
                .provider_runtime
                .model_routes
                .get(&continuation.started.model)
                != Some(&continuation.provider_connection_id)
        {
            return false;
        }
        let sources = &continuation.replay.used_compatible_sources;
        if !sources.is_empty()
            && !sources
                .is_subset(&self.compatible_provider_replay_sources(&continuation.started.model))
        {
            return false;
        }
        let Some(agent) = self.agent_runtime.agent_registry.agents.get(&sync.cid) else {
            return false;
        };
        if agent.dispatch.terminating
            || agent.dispatch.pending_cancel.is_some()
            || agent.identity.runtime_incarnation != continuation.runtime_incarnation
            || agent.identity.session_id != self.session_runtime.current_session_id
            || agent.identity.agent_id.as_deref() != Some(continuation.started.agent_id.as_str())
            || sync.agent_id.as_ref() != Some(&continuation.started.agent_id)
        {
            return false;
        }
        let owner_matches = match (
            continuation.started.operation,
            &agent.dispatch.activation_dispatch,
        ) {
            (
                tau_proto::PromptOperation::Inference,
                path_crate_agent::ActivationDispatchState::DispatchUncertain {
                    agent_prompt_id,
                    dispatch,
                    ..
                },
            ) => {
                agent_prompt_id == &continuation.started.agent_prompt_id
                    && dispatch.model == continuation.started.model
                    && dispatch.operation == continuation.started.operation
            }
            (
                tau_proto::PromptOperation::StandaloneCompaction,
                path_crate_agent::ActivationDispatchState::Running {
                    active_attempt_id: compact_prompt_id,
                    model,
                    ..
                },
            ) => {
                compact_prompt_id == &continuation.started.agent_prompt_id
                    && model == &continuation.started.model
            }
            _ => false,
        };
        if !owner_matches
            || (!require_compact_fact
                && self
                    .dormant_repair_owns_prompt(&sync.cid, &continuation.started.agent_prompt_id))
        {
            return false;
        }
        !require_compact_fact
            || self
                .session_runtime
                .agent_store
                .agent(continuation.started.agent_id.as_str())
                .is_some_and(|tree| tree.prompt_started_is_dispatchable(&continuation.started))
    }

    pub(super) fn prompt_publication_is_authorized(
        &self,
        event: &Event,
        sync: Option<&ConversationHeadSync>,
    ) -> bool {
        let prompt_event = matches!(
            event,
            Event::AgentPromptStarted(_) | Event::AgentPromptCreated(_)
        );
        if !prompt_event {
            return true;
        }
        let Some(sync) = sync else {
            return false;
        };
        if let Event::AgentPromptStarted(started) = event
            && let Some(AgentPublishCompletion::OutputLengthPreDeliveryFailure { response, .. }) =
                sync.completion()
        {
            return response.agent_prompt_id == started.agent_prompt_id
                && response.agent_id == started.agent_id
                && self
                    .agent_runtime
                    .agent_registry
                    .agents
                    .get(&sync.cid)
                    .is_some_and(|agent| {
                        matches!(
                            &agent.turn.output_length_continuation,
                            path_crate_agent::OutputLengthContinuationState::Active(continuation)
                                if continuation.plan.agent_prompt_id == started.agent_prompt_id
                                    && continuation.plan.dispatch.model == started.model
                                    && continuation.plan.dispatch.operation == started.operation
                                    && Some(&continuation.plan.owner.outer_turn_id)
                                        == started.outer_turn_id.as_ref()
                        )
                    });
        }
        let Some(continuation) = sync.prompt_dispatch() else {
            return false;
        };
        let Some(phase) = sync.prompt_dispatch_phase() else {
            return false;
        };
        let phase_matches = match (event, phase) {
            (Event::AgentPromptStarted(started), PromptDispatchPhase::Materialization) => {
                started == &continuation.started
            }
            (Event::AgentPromptCreated(prompt), PromptDispatchPhase::Delivery) => {
                prompt.agent_prompt_id == continuation.started.agent_prompt_id
                    && prompt.agent_id == continuation.started.agent_id
                    && prompt.session_id == continuation.started.session_id
                    && prompt.model == continuation.started.model
                    && Some(prompt.model_params) == continuation.started.model_params
                    && prompt.operation == continuation.started.operation
                    && prompt.originator == continuation.started.originator
                    && prompt.ctx_id == continuation.started.ctx_id
            }
            _ => false,
        };
        phase_matches
            && self.prompt_dispatch_runtime_matches(
                sync,
                continuation,
                phase == PromptDispatchPhase::Delivery,
            )
    }

    pub(super) fn fail_prompt_dispatch_continuation(
        &mut self,
        sync: Option<&ConversationHeadSync>,
        reason: &str,
    ) {
        let Some(continuation) = sync.and_then(ConversationHeadSync::prompt_dispatch) else {
            self.emit_harness_failure(reason);
            return;
        };
        let prompt_id = continuation.started.agent_prompt_id.clone();
        let provider_connection_id = continuation.provider_connection_id.clone();
        if let Some(timing) = &continuation.materialization_timing {
            timing.finish_failure();
        }
        self.prompt_coordination
            .prompt_runtime
            .pending_dispatches
            .remove(&prompt_id);
        self.recover_failed_provider_prompt_route_metadata(
            &continuation.started,
            &provider_connection_id,
            reason,
        );
    }

    /// Only a successful directed send advances the warning tenure.
    fn observe_provider_switch(&mut self, sync: &ConversationHeadSync) {
        let continuation = sync.prompt_dispatch().expect("authorized prompt delivery");
        let cid = &sync.cid;
        let model = &continuation.started.model;
        let warn = self
            .agent_runtime
            .agent_registry
            .agents
            .get_mut(cid)
            .is_some_and(|agent| {
                agent
                    .dispatch
                    .provider_switch_warning
                    .observe(&model.provider, continuation.replay.omitted)
            });
        if warn {
            self.emit_notice(
                tau_proto::notice_kind::HARNESS_INTERNAL_WARNING,
                tau_proto::NoticeLevel::Warning,
                tau_proto::NoticePurpose::Diagnostic,
                &format!("Agent {cid}: incompatible or unknown-origin provider-specific context was omitted for provider {}; continuation is best effort.", model.provider),
            );
        }
    }

    /// Persist one stamped message fact before exposing it to any consumer.
    ///
    /// The ordinary publication path has already resolved interception before
    /// calling this canonical-fact commit path.
    #[cfg(test)]
    pub(crate) fn commit_message_fact(
        &mut self,
        source: Option<&tau_proto::ConnectionId>,
        event: Event,
    ) -> bool {
        self.commit_message_fact_with_recorded_at(source, event, Instant::now(), None, None)
            .is_ok()
    }

    fn commit_message_fact_with_recorded_at(
        &mut self,
        source: Option<&tau_proto::ConnectionId>,
        event: Event,
        received_at: Instant,
        recorded_at: Option<tau_proto::UnixMicros>,
        route: Option<&super::message_routing::ReportRoute>,
    ) -> Result<Option<tau_core::AgentAppendOutcome>, ()> {
        debug_assert_eq!(event.name().category(), &tau_proto::EventCategory::Message);
        if let Some(delay) = event.delivery_delay()
            && delay != Duration::MAX
            && received_at.checked_add(delay).is_none()
        {
            self.emit_harness_failure("source delivery delay exceeds the monotonic clock range");
            return Err(());
        }
        let recorded_at = recorded_at.unwrap_or_else(tau_proto::UnixMicros::now);
        let source_id = source.cloned();
        let persisted_agent =
            match self.persist_message_fact_record(source, &event, recorded_at, route) {
                Ok(outcome) => outcome,
                Err(error) => {
                    tracing::warn!(
                        target: "tau_harness",
                        event = %event.name(),
                        %error,
                        "message fact append failed before delivery"
                    );
                    self.emit_harness_failure(&format!(
                        "message fact {} failed to persist: {error}",
                        event.name()
                    ));
                    return Err(());
                }
            };
        let skip_debug_log = self.suppress_event_debug(&event, None);
        if !skip_debug_log && let Some(log) = &mut self.runtime_io.debug_log {
            let result = log.log_published_event(source_id.as_ref(), &event, recorded_at);
            self.observe_debug_log_result(result);
        }

        let seq = self.runtime_io.event_log.reserve_seq();
        #[cfg(test)]
        self.runtime_io.event_log.record_for_test(
            seq,
            recorded_at,
            source_id.clone(),
            event.clone(),
        );
        #[cfg(not(test))]
        let _ = seq;
        let observation = persisted_agent.as_ref().map(|(_, outcome)| outcome.clone());
        let mut delivery = tau_proto::EventDelivery::live(recorded_at, event.clone());
        delivery.agent_observation = observation.as_ref().map(|o| o.observation_id);
        let frame = HarnessOutputMessage::Deliver(delivery);
        self.runtime_io
            .bus
            .publish_from_excluding_kinds_without_report(source, frame, &[]);
        if let Some((agent_id, outcome)) = persisted_agent {
            self.activate_projected_message_fact(&agent_id, outcome, &event, received_at);
        }
        self.with_derived_publish_source(source.cloned(), |harness| {
            harness.react_to_committed_event(source, &event, None, Some(received_at), false, None);
        });
        Ok(observation)
    }

    /// Append a direct agent semantic fact after any explicit lifecycle stop.
    pub(super) fn append_direct_agent_semantic_event(
        &mut self,
        agent_id: &str,
        parent: tau_core::AgentEventParent,
        event: Event,
    ) -> Result<tau_core::AgentAppendOutcome, HarnessError> {
        let creation = match &event {
            Event::AgentStarted(started) => Some(started.clone()),
            _ => None,
        };
        if creation.is_some()
            && self
                .session_runtime
                .agent_store
                .agent_persistence(agent_id)
                .is_durable()
            && !self
                .session_runtime
                .agent_store
                .agent_id_is_reserved(agent_id)
        {
            self.session_runtime
                .agent_store
                .reserve_new_agent(agent_id)
                .map_err(HarnessError::AgentStore)?;
        }
        let outcome = self
            .session_runtime
            .agent_store
            .append_agent_event_at(agent_id, None, parent, event, tau_proto::UnixMicros::now())
            .map_err(HarnessError::AgentStore)?;
        self.check_history_pin_budget();
        if let Some(started) = creation {
            self.record_agent_creator_topology(&started);
        }
        Ok(outcome)
    }

    /// Folds one committed creation fact into the runtime-only creator graph.
    pub(super) fn record_agent_creator_topology(&mut self, started: &tau_proto::AgentStarted) {
        let outcome = self.agent_runtime.agent_registry.creator_topology.record(
            started.agent_id.clone(),
            started.creator.as_ref(),
            &self.session_runtime.current_session_id,
        );
        match outcome {
            RecordCreatorOutcome::Recorded => {
                let registry = &mut self.agent_runtime.agent_registry;
                let changed = registry
                    .cost_ledger
                    .attach_existing_subtree(&started.agent_id, &registry.creator_topology);
                for ancestor in changed {
                    if let Some(cid) = self
                        .agent_runtime
                        .agent_registry
                        .agent_routes
                        .get(&ancestor)
                        .cloned()
                    {
                        self.emit_agent_stats_updated(&cid);
                    }
                }
            }
            RecordCreatorOutcome::AlreadyRecorded
            | RecordCreatorOutcome::NoCreatorEdge
            | RecordCreatorOutcome::ForeignSession => {}
            RecordCreatorOutcome::RejectedSelf => {
                tracing::warn!(
                    target: "tau_harness",
                    agent_id = %started.agent_id,
                    "ignoring self-referential authenticated agent creator"
                );
            }
            RecordCreatorOutcome::RejectedCycle => {
                tracing::warn!(
                    target: "tau_harness",
                    agent_id = %started.agent_id,
                    "ignoring cyclic authenticated agent creator"
                );
            }
            RecordCreatorOutcome::Conflict { existing_creator } => {
                tracing::warn!(
                    target: "tau_harness",
                    agent_id = %started.agent_id,
                    %existing_creator,
                    "ignoring conflicting authenticated agent creator"
                );
            }
        }
    }

    /// Seeds the current runtime topology from one validated loaded creation
    /// fact.
    pub(super) fn seed_agent_creator_topology(&mut self, agent_id: &AgentId) {
        let creation = self
            .session_runtime
            .agent_store
            .loaded_agent_creation(agent_id)
            .map(|(started, _)| started.clone());
        if let Some(creation) = creation {
            self.record_agent_creator_topology(&creation);
        }
    }

    /// Select and append the canonical journal record for one stamped fact.
    pub(super) fn persist_message_fact_record(
        &mut self,
        source: Option<&tau_proto::ConnectionId>,
        event: &Event,
        recorded_at: tau_proto::UnixMicros,
        route: Option<&super::message_routing::ReportRoute>,
    ) -> Result<Option<(tau_proto::AgentId, tau_core::AgentAppendOutcome)>, HarnessError> {
        let source = source
            .cloned()
            .map(tau_core::PersistedEventSource::Connection);
        let known_agent = self.message_journal(event, route)?;
        if let Some(agent_id) = known_agent {
            let outcome = self
                .session_runtime
                .agent_store
                .append_agent_message_fact_at(
                    agent_id.as_str(),
                    source,
                    event.clone(),
                    recorded_at,
                )?;
            let creation = self
                .session_runtime
                .agent_store
                .loaded_agent_creation_record(&agent_id)
                .map(|r| r.observation_id);
            self.observe_native_base(
                &agent_id,
                creation,
                (outcome.seq.get(), outcome.observation_id),
                event,
            );
            self.check_history_pin_budget();
            return Ok(Some((agent_id, outcome)));
        } else {
            self.session_runtime
                .store
                .append_session_event_at_with_persistence(
                    self.session_runtime.current_session_id.as_str(),
                    source,
                    event.clone(),
                    recorded_at,
                    self.session_runtime.storage_mode.session_persistence(),
                )?;
            self.observe_session_native_blocker(event);
        }
        Ok(None)
    }

    /// Place and activate one valid live incoming fact after canonical append.
    pub(super) fn activate_projected_message_fact(
        &mut self,
        agent_id: &tau_proto::AgentId,
        outcome: tau_core::AgentAppendOutcome,
        event: &Event,
        received_at: Instant,
    ) {
        let Some(Ok(projection)) = tau_proto::project_message_fact(event) else {
            return;
        };
        let Some(cid) = self
            .agent_runtime
            .agent_registry
            .agent_routes
            .get(agent_id.as_str())
            .cloned()
        else {
            return;
        };
        if outcome.folded_node_id.is_some()
            && let Some(node_id) = outcome.selected_head_id
            && let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid)
        {
            agent.identity.head = Some(node_id);
            agent.execution.result_dedup.note_head_advanced_to(node_id);
        }
        if projection.activates_model {
            self.activate_committed_fact(
                &cid,
                &outcome,
                event,
                received_at,
                path_crate_agent::PendingMessageWakeSource::MessageFact {
                    durable_event_seq: outcome.seq,
                    identity: PendingMessageIdentity::from_event(event),
                },
                tau_proto::ActivationKind::ExternalMessage,
            );
        }
    }

    /// Drive one journal-backed input through the ordinary selected-branch wake
    /// queue.
    pub(super) fn activate_committed_fact(
        &mut self,
        cid: &AgentId,
        outcome: &tau_core::AgentAppendOutcome,
        event: &Event,
        received_at: Instant,
        source: path_crate_agent::PendingMessageWakeSource,
        kind: tau_proto::ActivationKind,
    ) {
        let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) else {
            return;
        };
        if agent.dispatch.terminating
            || agent
                .dispatch
                .pending_message_wakes
                .iter()
                .any(|wake| wake.source.durable_event_seq() == outcome.seq)
        {
            return;
        }
        agent.turn.idle_compaction = None;
        let activation = tau_proto::ObservationId::random();
        agent
            .dispatch
            .pending_message_wakes
            .push_back(crate::agent::PendingMessageWake {
                ui_context_item: tau_proto::QueuedContextItem::from_event(event),
                source,
                node_id: outcome.folded_node_id,
                activation_observation: Some(activation),
                source_observation: Some(outcome.observation_id),
                delivery_schedule: None,
            });
        self.append_activation_queued(cid, activation, kind, Some(outcome.observation_id), None);
        let (admitted_at, delayed) = self.arm_latest_message_wake_delivery_with_advice(
            cid,
            received_at,
            event.delivery_delay(),
        );
        self.emit_agent_stats_updated(cid);
        if delayed {
            self.process_new_notification_delivery(admitted_at);
        } else {
            self.activate_waits_for(cid, activation);
            if !self.terminalize_uncertain_marked_owner_for_live_activation(cid) {
                self.try_advance_queue();
            }
        }
    }

    /// Own and drive one exact Stale terminal for an eligible uncertain
    /// ordinary inference. Repeated activating inputs coalesce behind the
    /// same owner.
    pub(super) fn terminalize_uncertain_marked_owner_for_live_activation(
        &mut self,
        cid: &AgentId,
    ) -> bool {
        if self
            .prompt_coordination
            .prompt_runtime
            .pending_uncertain_supersessions
            .contains_key(cid)
        {
            return true;
        }
        let Some((durable_agent_id, agent_prompt_id, originator)) = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| {
                if agent.dispatch.in_flight_prompt.is_none()
                    && let ActivationDispatchState::DispatchUncertain {
                        owner: InferenceCheckpointOwner::Inference,
                        agent_prompt_id,
                        ..
                    } = &agent.dispatch.activation_dispatch
                {
                    Some((
                        agent.identity.agent_id.clone()?,
                        agent_prompt_id.clone(),
                        agent.identity.originator.clone(),
                    ))
                } else {
                    None
                }
            })
        else {
            return false;
        };
        if self.has_parked_materialization(cid, &agent_prompt_id) {
            return false;
        }
        if let Some(terminal) = self
            .prompt_coordination
            .prompt_runtime
            .pending_replay_uncertain_stale
            .remove(cid)
            .filter(|terminated| terminated.agent_prompt_id == agent_prompt_id)
        {
            self.prompt_coordination
                .prompt_runtime
                .pending_uncertain_supersessions
                .insert(
                    cid.clone(),
                    PendingUncertainSupersession {
                        terminal: UncertainInferenceTerminal::Superseded(Box::new(terminal)),
                        phase: UncertainSupersessionPhase::Ready,
                    },
                );
            if self.session_runtime.turn_state.is_idle() {
                self.try_publish_ready_uncertain_supersession(cid);
            }
            return true;
        }
        if self
            .session_runtime
            .agent_store
            .agent(&durable_agent_id)
            .and_then(|tree| tree.marked_inference_through(&agent_prompt_id))
            .is_none()
        {
            return false;
        }
        self.prompt_coordination
            .prompt_runtime
            .pending_uncertain_supersessions
            .insert(
                cid.clone(),
                PendingUncertainSupersession {
                    terminal: UncertainInferenceTerminal::Superseded(Box::new(
                        AgentPromptTerminated {
                            automatic_compaction_decision: None,
                            agent_id: durable_agent_id,
                            agent_prompt_id,
                            reason: AgentPromptTerminationReason::Stale,
                            originator,
                        },
                    )),
                    phase: UncertainSupersessionPhase::Ready,
                },
            );
        if self.session_runtime.turn_state.is_idle() {
            self.try_publish_ready_uncertain_supersession(cid);
        }
        true
    }

    /// Publish a ready supersession only while the old ordinary checkpoint is
    /// still the sole live terminal authority.
    pub(super) fn try_publish_ready_uncertain_supersession(&mut self, cid: &AgentId) {
        if !self.session_runtime.turn_state.is_idle() {
            return;
        }
        let Some(pending) = self
            .prompt_coordination
            .prompt_runtime
            .pending_uncertain_supersessions
            .get(cid)
            .cloned()
        else {
            return;
        };
        if matches!(pending.terminal, UncertainInferenceTerminal::Interrupted(_))
            && self
                .agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .is_none_or(|agent| !self.session_initialized(&agent.identity.session_id))
        {
            return;
        }
        if pending.phase != UncertainSupersessionPhase::Ready
            || !self.uncertain_supersession_is_eligible(cid, pending.terminal.agent_prompt_id())
        {
            return;
        }
        if let Some(owner) = self
            .prompt_coordination
            .prompt_runtime
            .pending_uncertain_supersessions
            .get_mut(cid)
        {
            owner.phase = UncertainSupersessionPhase::PublicationPending;
        }
        let agent_prompt_id = pending.terminal.agent_prompt_id().clone();
        self.publish_event_for_agent_with_completion(
            cid,
            None,
            pending.terminal.event(),
            Some(AgentPublishCompletion::UncertainSupersession { agent_prompt_id }),
            false,
        );
    }

    /// Live pre-delivery callbacks still own dispatch even though the
    /// durable checkpoint alone would suggest an uncertain provider send.
    fn has_parked_materialization(&self, cid: &AgentId, agent_prompt_id: &AgentPromptId) -> bool {
        let Some(agent) = self.agent_runtime.agent_registry.agents.get(cid) else {
            return false;
        };
        self.parked_recall_prompt_id(cid) == Some(agent_prompt_id)
            || self
                .prompt_coordination
                .provider_admission
                .pending
                .get(cid)
                .is_some_and(|pending| {
                    pending.is_preparing(
                        agent_prompt_id,
                        agent.identity.runtime_incarnation,
                        self.session_runtime.current_session_generation,
                    )
                })
            || agent.identity.agent_id.as_ref().is_some_and(|agent_id| {
                self.prompt_coordination
                    .context_discovery
                    .parked_materializations
                    .get(agent_id)
                    .is_some_and(|parked| {
                        &parked.cid == cid
                            && &parked.prompt_id == agent_prompt_id
                            && parked.runtime_incarnation == agent.identity.runtime_incarnation
                    })
            })
    }

    /// Return whether no provider terminal, retained continuation, tool,
    /// compaction, output-length, or finish owner competes with this Stale.
    pub(super) fn uncertain_supersession_is_eligible(
        &self,
        cid: &AgentId,
        agent_prompt_id: &AgentPromptId,
    ) -> bool {
        let Some(agent) = self.agent_runtime.agent_registry.agents.get(cid) else {
            return false;
        };
        if self.has_parked_materialization(cid, agent_prompt_id) {
            return false;
        }
        let compaction_publication_targets_agent = |event: &Event| {
            let target = match event {
                Event::AgentManualCompactionRequested(requested) => &requested.target_agent_id,
                Event::AgentStandaloneCompactionStarted(started) => &started.agent_id,
                Event::AgentStandaloneCompactionFailed(failed) => &failed.agent_id,
                _ => return false,
            };
            agent.identity.agent_id.as_ref() == Some(target)
        };
        let compaction_publication_pending = self
            .runtime_io
            .publication
            .pending_intercept
            .as_ref()
            .is_some_and(|pending| compaction_publication_targets_agent(&pending.event))
            || self
                .runtime_io
                .publication
                .deferred
                .iter()
                .any(|pending| compaction_publication_targets_agent(pending.event()));
        // Only the retained cold-recovery terminal may release a successful
        // compaction's inference owner. HumanUI Stale authority stays ordinary.
        let interrupted_recovery = self.has_interrupted_inference_terminal(cid, agent_prompt_id);
        let eligible = self.uncertain_supersession_owner_exists(cid, agent_prompt_id)
            && agent.dispatch.in_flight_prompt.is_none()
            && agent.dispatch.pending_cancel.is_none()
            && !matches!(
                agent.turn.outer_turn,
                path_crate_agent::OuterTurnRuntimeState::FinishInFlight(_)
                    | path_crate_agent::OuterTurnRuntimeState::FinishRetry(_)
            )
            && agent.turn.automatic_compaction.transaction_id().is_none()
            && matches!(
                agent.turn.output_length_continuation,
                path_crate_agent::OutputLengthContinuationState::None
                    | path_crate_agent::OutputLengthContinuationState::Spent { .. }
            )
            && !self.agent_has_open_foreground_tool_round(cid)
            && !self
                .tool_routing
                .tool_runtime
                .tool_agents
                .values()
                .any(|owner| owner == cid)
            && !self
                .tool_routing
                .tool_runtime
                .background_completion_targets
                .values()
                .any(|owner| owner == cid)
            && !self
                .provider_runtime
                .pending_prompts
                .contains_key(agent_prompt_id)
            && !self.provider_terminal_publication_pending(cid, agent_prompt_id)
            && !self
                .prompt_coordination
                .prompt_runtime
                .pending_publish_completions
                .contains_key(cid)
            && !compaction_publication_pending
            && agent.identity.agent_id.as_ref().is_none_or(|agent_id| {
                let compaction = &self.prompt_coordination.compaction_runtime;
                !compaction
                    .pending_manual_acceptances
                    .keys()
                    .any(|key| key.belongs_to(agent_id))
                    && !compaction
                        .accepted_manual_tools
                        .iter()
                        .any(|(key, accepted)| {
                            key.belongs_to(agent_id)
                                && !(interrupted_recovery && accepted.request.is_ui_request())
                        })
                    && !compaction.pending_ui_after_wait.contains_key(cid)
                    && !compaction.rejected_ui_boundary_facts.contains_key(cid)
            });
        if !eligible {
            return false;
        }
        agent
            .identity
            .agent_id
            .as_deref()
            .and_then(|agent_id| self.session_runtime.agent_store.agent(agent_id))
            .is_some_and(|tree| {
                if interrupted_recovery {
                    matches!(
                        tree.inference_dispatch_recovery(),
                        Some(tau_core::InferenceDispatchRecovery::DispatchUncertain(checkpoint))
                            if &checkpoint.agent_prompt_id == agent_prompt_id
                                && tree.is_ancestor_head(
                                    checkpoint.through,
                                    tree.head().map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node),
                                )
                    )
                } else {
                    true
                }
            })
    }

    /// Whether the exact unresolved owner still needs its retained terminal,
    /// independently of temporary publication, branch, or tool competition.
    fn uncertain_supersession_owner_exists(
        &self,
        cid: &AgentId,
        agent_prompt_id: &AgentPromptId,
    ) -> bool {
        let Some(agent) = self.agent_runtime.agent_registry.agents.get(cid) else {
            return false;
        };
        let interrupted = self.has_interrupted_inference_terminal(cid, agent_prompt_id);
        matches!(
            &agent.dispatch.activation_dispatch,
            ActivationDispatchState::DispatchUncertain { owner, agent_prompt_id: prompt_id, .. }
                if prompt_id == agent_prompt_id
                    && (matches!(owner, InferenceCheckpointOwner::Inference) || interrupted)
        ) && agent
            .identity
            .agent_id
            .as_deref()
            .and_then(|id| self.session_runtime.agent_store.agent(id))
            .is_some_and(|tree| {
                if interrupted {
                    matches!(tree.inference_dispatch_recovery(),
                        Some(tau_core::InferenceDispatchRecovery::DispatchUncertain(checkpoint))
                            if &checkpoint.agent_prompt_id == agent_prompt_id
                                && tree.inference_checkpoint_allows_interrupted_retry(&checkpoint))
                } else {
                    tree.marked_inference_through(agent_prompt_id).is_some()
                }
            })
    }

    /// Only the exact retained cold terminal can settle a checkpoint ahead of
    /// queued UI work.
    pub(super) fn has_interrupted_inference_terminal(
        &self,
        cid: &AgentId,
        agent_prompt_id: &AgentPromptId,
    ) -> bool {
        self.prompt_coordination
            .prompt_runtime
            .pending_uncertain_supersessions
            .get(cid)
            .is_some_and(|pending| {
                matches!(
                    &pending.terminal, UncertainInferenceTerminal::Interrupted(response)
                        if &response.agent_prompt_id == agent_prompt_id
                )
            })
    }

    /// Drive HumanUI supersessions accepted during initialization immediately
    /// before the first normal FIFO drain.
    pub(super) fn try_publish_ready_uncertain_supersessions(&mut self) {
        if !self.session_runtime.turn_state.is_idle() {
            return;
        }
        let pending = self
            .prompt_coordination
            .prompt_runtime
            .pending_uncertain_supersessions
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        for cid in pending {
            self.try_publish_ready_uncertain_supersession(&cid);
        }
    }

    /// Retire a not-yet-canonical Stale because the exact provider terminal
    /// regained priority.
    pub(super) fn retire_uncertain_supersession_for_provider_terminal(
        &mut self,
        cid: &AgentId,
        agent_prompt_id: &AgentPromptId,
    ) {
        if !self
            .prompt_coordination
            .prompt_runtime
            .pending_uncertain_supersessions
            .get(cid)
            .is_some_and(|pending| pending.terminal.agent_prompt_id() == agent_prompt_id)
        {
            return;
        }
        let pending_matches = self
            .runtime_io
            .publication
            .pending_intercept
            .as_ref()
            .is_some_and(|pending| {
                pending
                    .sync_head_for
                    .as_ref()
                    .and_then(ConversationHeadSync::completion)
                    .is_some_and(|completion| {
                        matches!(
                            completion,
                            AgentPublishCompletion::UncertainSupersession {
                                agent_prompt_id: owner,
                                ..
                            } if owner == agent_prompt_id
                        )
                    })
            });
        if pending_matches {
            let pending = self
                .runtime_io
                .publication
                .pending_intercept
                .take()
                .expect("matched uncertain supersession intercept");
            self.suspend_interceptor_after_destructive_cancel(&pending.conn_id);
        }
        self.runtime_io.publication.deferred.retain(|pending| {
            !pending.completion().is_some_and(|completion| {
                matches!(
                    completion,
                    AgentPublishCompletion::UncertainSupersession {
                        agent_prompt_id: owner,
                        ..
                    } if owner == agent_prompt_id
                )
            })
        });
        if self
            .prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .get(cid)
            .is_some_and(|entry| {
                matches!(
                    &entry.completion,
                    AgentPublishCompletion::UncertainSupersession {
                        agent_prompt_id: owner,
                        ..
                    } if owner == agent_prompt_id
                )
            })
        {
            self.prompt_coordination
                .prompt_runtime
                .pending_publish_completions
                .remove(cid);
        }
        self.prompt_coordination
            .prompt_runtime
            .pending_uncertain_supersessions
            .remove(cid);
        if pending_matches {
            self.drain_deferred_publishes();
            self.drain_publish_idle_dispatches();
        }
    }

    /// Final commit: persist (when applicable), append to the event
    /// log, and broadcast on the bus. Does not consult interception
    /// state — the caller is responsible for getting here only when the chain
    /// has resolved. After broadcast, it runs captured peer-event consumers
    /// and other post-commit reactions, including deferred agent dispatch
    /// and per-publish conversation `head` synchronization.
    ///
    /// Provider execution reports are the explicit exception: after their raw
    /// observer frame commits, this method moves the remaining event directly
    /// into canonical report processing and returns. That closed report family
    /// has no generic reaction match and cannot carry synchronization,
    /// completion, watch-retirement, or external-receive authority. Keep that
    /// invariant aligned when adding post-commit behavior for a report event.
    pub(crate) fn commit_event(
        &mut self,
        source: Option<&tau_proto::ConnectionId>,
        peer_context: &interception::PeerPublicationContext,
        event: Event,
        persist: bool,
        sync_head_for: Option<ConversationHeadSync>,
        owners: interception::PublicationOutcomeOwners,
    ) {
        // A move can retire a committed plan while its exact start waits
        // for interception or persistence capacity. Never submit a stale
        // start, even if the user has since returned to the original head.
        if let Event::AgentStandaloneCompactionStarted(started) = &event
            && let Some(previous) = &started.supersedes
            && matches!(
                started.trigger,
                tau_proto::StandaloneCompactionTrigger::AutomaticContextRetreat { .. }
                    | tau_proto::StandaloneCompactionTrigger::AutomaticOutputLengthContinuation { .. }
            )
            && let Some(tau_core::StandaloneCompactionRecovery::Blocked { failed, .. }) = self
                .session_runtime
                .agent_store
                .agent(started.agent_id.as_str())
                .and_then(tau_core::AgentTree::standalone_compaction_recovery)
            && &failed.transaction_id == previous
            && local_summary_continuation::reserved_successor(&failed)
                == Some(&started.transaction_id)
        {
            self.settle_final_compaction_failure(&failed, source);
            return;
        }
        if !self.direct_start_current(peer_context, &event) {
            self.reject_invalid_start(peer_context);
            return;
        }
        if !self.admit_exec_start_publication(peer_context, &event) {
            return;
        }
        if let Some(pending) = peer_context.message_acceptance.as_deref() {
            let accepted_event = pending.original.as_ref();
            if !self.admit_message_acceptance(pending, accepted_event) {
                return;
            }
            if let Ok(Some(append)) = self.commit_message_fact_with_recorded_at(
                source,
                accepted_event.clone(),
                pending.admission.received_at,
                None,
                None,
            ) {
                self.complete_message_acceptance(pending, accepted_event, append);
            } else {
                self.finish_message_acceptance(
                    pending,
                    tau_proto::MessageAcceptanceOutcome::Rejected {
                        reason: "canonical message admission failed".to_owned(),
                    },
                );
            }
            return;
        }
        if let Event::SessionPeerLaneChanged(change) = &event {
            if source != Some(super::harness_connection_id()) || !self.admit_peer_lane(change) {
                self.finish_peer_lane(change, Err("peer lane was not committed"));
                return;
            }
            let change = change.clone();
            self.commit_event_inner(source, peer_context, event, persist, sync_head_for, owners);
            self.finish_peer_lane(&change, Ok(()));
            return;
        }
        if let Event::SessionPeerConsentChanged(change) = &event {
            if source != Some(super::harness_connection_id()) || !self.admit_peer_consent(change) {
                self.finish_peer_consent(change, false);
                return;
            }
            let change = change.clone();
            self.commit_event_inner(source, peer_context, event, persist, sync_head_for, owners);
            self.finish_peer_consent(&change, true);
            return;
        }
        if let Event::SessionChannelRouteChanged(change) = &event {
            if !self.admit_channel_route_change(change) {
                return;
            }
            let change = change.clone();
            self.commit_event_inner(source, peer_context, event, persist, sync_head_for, owners);
            self.finish_channel_route_change(&change, true);
            return;
        }
        if let Event::AgentCompactionArchiveReady(ready) = &event
            && !sync_head_for
                .as_ref()
                .is_some_and(|sync| self.archive_locator_is_current(&sync.cid, ready))
        {
            return;
        }
        let passive = match &event {
            Event::AgentPassiveContextAppended(appended) => {
                if !self.admit_passive_context_commit(appended) {
                    return;
                }
                Some(appended.clone())
            }
            _ => None,
        };
        self.commit_event_inner(source, peer_context, event, persist, sync_head_for, owners);
        if let Some(appended) = passive {
            self.finish_passive_context_commit(&appended);
        }
    }

    /// Perform one already-admitted ordinary publication.
    fn commit_event_inner(
        &mut self,
        source: Option<&tau_proto::ConnectionId>,
        peer_context: &interception::PeerPublicationContext,
        event: Event,
        persist: bool,
        mut sync_head_for: Option<ConversationHeadSync>,
        owners: interception::PublicationOutcomeOwners,
    ) {
        if self.discard_launch_after_agent_shutdown(&event, peer_context, sync_head_for.as_ref()) {
            return;
        }
        let interception::PublicationOutcomeOwners {
            mut ui_interaction,
            mut prompt_acceptance,
            start: mut start_owner,
        } = owners;
        if let Some(reload) = &peer_context.reload
            && !matches!(&event, Event::SessionAgentLoaded(loaded) if self.reload_may_commit(reload, loaded))
        {
            if let Some(owner) = start_owner.take() {
                self.reject_start_phase(owner, tau_proto::AgentStartFailure::Canceled);
            }
            return;
        }
        if ui_interaction
            .as_ref()
            .is_some_and(|owner| !self.ui_interaction_is_current(owner, &event))
        {
            self.reject_ui_interaction(
                *ui_interaction.take().expect("checked UI interaction"),
                "visible UI input lost its agent or session before acceptance",
            );
            return;
        }
        // Interception can change the target. Check the final live move here,
        // keeping replay of historical head moves independent of UI policy.
        if let Event::AgentHeadMoved(moved) = &event
            && self
                .session_runtime
                .agent_store
                .agent(moved.agent_id.as_str())
                .is_some_and(|tree| tree.splits_completed_tool_round(moved.head))
            && let Some(owner) = ui_interaction.take()
        {
            self.reject_ui_interaction(*owner, "navigation would split tool call from results");
            return;
        }
        let mut event = event;
        if let Event::AgentExecFinal(answer) = &event
            && !self.admit_exec_final(answer, sync_head_for.as_ref())
        {
            return;
        }
        self.stamp_delayed_user_prompt(&mut event, sync_head_for.as_ref());
        self.arbitrate_prompt_terminal_cancellation(&mut event, &mut sync_head_for);
        let watch_retirement = sync_head_for
            .as_ref()
            .and_then(ConversationHeadSync::watch_retirement)
            .cloned();
        if let Some(completion) = watch_retirement.as_ref()
            && !watch_retirement_event_matches(&event, completion)
        {
            self.finish_watch_retirement_delivery(completion, false);
            self.emit_harness_failure(
                "watch lifecycle publication was replaced with an invalid event",
            );
            if let Some(owner) = start_owner.take() {
                self.reject_start_phase(owner, tau_proto::AgentStartFailure::Internal);
            }
            return;
        }
        if let Some(completion) = watch_retirement.as_ref()
            && self.watch_retirement_recipient(completion.watcher_id.as_str())
                != sync_head_for.as_ref().map(|sync| &sync.cid)
        {
            self.finish_watch_retirement_delivery(completion, false);
            return;
        }
        if !self.prompt_publication_is_authorized(&event, sync_head_for.as_ref()) {
            self.fail_prompt_dispatch_continuation(
                sync_head_for.as_ref(),
                "prompt publication lost its compact-fact delivery authority",
            );
            if let Some(owner) = start_owner.take() {
                self.reject_start_phase(owner, tau_proto::AgentStartFailure::Internal);
            }
            return;
        }
        if event.message_agent_target().is_some() {
            // ast-grep-ignore: debug-assert-expression-must-not-mutate
            debug_assert!(persist, "canonical message facts must be durable");
            let _ = self.commit_message_fact_with_recorded_at(
                source,
                event,
                peer_context.received_at.unwrap_or_else(Instant::now),
                peer_context.recorded_at,
                peer_context.report_route.as_deref(),
            );
            return;
        }
        if !self.validate_peer_review_update(&event)
            || !self.validate_pending_external_receive_before_commit(&event)
        {
            return;
        }
        if let Event::AgentMessageReceived(message) = &event
            && let Some(received_at) = peer_context.received_at
            && let Err(error) =
                self.validate_agent_message_delivery_delay(message.delivery_delay, received_at)
        {
            self.emit_harness_failure(&error);
            return;
        }
        if !self.synchronized_inference_checkpoint_has_live_owner(&event, sync_head_for.as_ref()) {
            self.rollback_rejected_activation_successor(&event);
            self.emit_info("dropping stale synchronized inference checkpoint after teardown");
            if let Some(owner) = start_owner.take() {
                self.reject_start_phase(owner, tau_proto::AgentStartFailure::DispatchRejected);
            }
            return;
        }
        let reactive_recovery_claim = matches!(
            sync_head_for
                .as_ref()
                .and_then(ConversationHeadSync::completion),
            Some(AgentPublishCompletion::ReactiveContextRecoveryStart { .. })
        ) && matches!(
            event,
            Event::AgentStandaloneCompactionStarted(tau_proto::AgentStandaloneCompactionStarted {
                trigger: tau_proto::StandaloneCompactionTrigger::ReactiveContextOverflow { .. },
                ..
            })
        );
        if !reactive_recovery_claim && !self.activation_successor_matches_selected_head(&event) {
            self.rollback_rejected_activation_successor(&event);
            self.emit_harness_failure(&format!(
                "dropping stale off-branch activation successor {}",
                event.name()
            ));
            if let Some(owner) = start_owner.take() {
                self.reject_start_phase(owner, tau_proto::AgentStartFailure::DispatchRejected);
            }
            return;
        }
        if sync_head_for.as_ref().is_some_and(|sync| {
            sync.completion().is_some_and(|completion| {
                !matches!(
                    completion,
                    AgentPublishCompletion::StandaloneExecutionAccounting { .. }
                )
            }) && (sync.session_generation != self.session_runtime.current_session_generation
                || !self
                    .agent_runtime
                    .agent_registry
                    .agents
                    .get(&sync.cid)
                    .is_some_and(|agent| {
                        agent.identity.session_id == self.session_runtime.current_session_id
                            && !agent.dispatch.terminating
                            && sync.agent_id.as_ref().is_none_or(|agent_id| {
                                agent.identity.agent_id.as_deref() == Some(agent_id.as_str())
                            })
                    }))
        }) {
            self.emit_info("dropping stale completion publication after agent/session teardown");
            if let Some(owner) = start_owner.take() {
                self.reject_start_phase(owner, tau_proto::AgentStartFailure::Canceled);
            }
            return;
        }
        if self.discard_stale_challenge_steer(sync_head_for.as_ref()) {
            return;
        }
        if self.discard_stale_tool_runtime_reminder(sync_head_for.as_ref()) {
            return;
        }
        if let Some(sync) = sync_head_for.as_ref()
            && let Some(batch_parent) = sync.completion().and_then(|completion| match completion {
                AgentPublishCompletion::GatedFinal { batch_parent, .. }
                | AgentPublishCompletion::OutputLengthContinuation { batch_parent, .. }
                | AgentPublishCompletion::OutputLengthSteer { batch_parent, .. } => {
                    Some(*batch_parent)
                }
                _ => None,
            })
            && self.selected_head_for_agent(&sync.cid) != Some(batch_parent)
        {
            // Selection gates admission, but a marked response still folds
            // at its original inference checkpoint.
            let semantic_parent = sync
                .fold_parent
                .unwrap_or_else(|| tau_core::AgentEventParent::from_head(batch_parent));
            self.retain_rejected_agent_publish(
                sync_head_for.as_ref(),
                &event,
                semantic_parent,
                source,
            );
            self.emit_info("retaining branch-owned publication until its exact parent is selected");
            return;
        }
        if matches!(&event, Event::AgentStartFailed(_))
            && start_owner
                .as_ref()
                .is_some_and(|owner| owner.expected_phase == StartPhase::ClosingFailure)
            && !self.start_terminal_live_admission_available()
        {
            let owner = start_owner
                .take()
                .expect("matched startup terminal must retain its outcome owner");
            self.retain_start_terminal(event, owner);
            return;
        }
        self.runtime_io
            .provider_terminal_timing
            .finish_canonical_enqueue_at_commit_entry(&event);
        let provider_terminal_timing = self
            .runtime_io
            .provider_terminal_timing
            .canonical_commit_timing(&event);
        let mut commit_timing = CommitEventTiming::new(event.name(), provider_terminal_timing);
        // When this publish was stamped with a conversation, fold
        // the event onto that agent's branch directly. This
        // skips the `UiNavigateTree` head-bouncing dance that
        // `publish_for_agent_from` used to do — the explicit
        // parent in `apply_event_at` does the same job without
        // touching the global cursor.
        let parent_for_fold =
            if let Some(parent) = sync_head_for.as_ref().and_then(|sync| sync.fold_parent) {
                parent
            } else if sync_head_for.as_ref().is_some_and(|s| {
                self.agent_runtime
                    .agent_registry
                    .agents
                    .get(&s.cid)
                    .is_some_and(|c| c.identity.head.is_none())
            }) {
                tau_core::AgentEventParent::Root
            } else {
                sync_head_for
                    .as_ref()
                    .and_then(|s| {
                        self.agent_runtime
                            .agent_registry
                            .agents
                            .get(&s.cid)
                            .and_then(|c| c.identity.head)
                    })
                    .map(tau_core::AgentEventParent::Under)
                    .unwrap_or(tau_core::AgentEventParent::InheritHead)
            };
        // Stamp once and share with every downstream observer: the durable
        // record on disk, the debug JSONL line, and the wire delivery.
        // Sampling the clock separately would let timing analyses
        // disagree with what live subscribers saw.
        let source_id = source.cloned();
        let recorded_at = peer_context
            .recorded_at
            .unwrap_or_else(tau_proto::UnixMicros::now);
        let persistence_source = match &event {
            // A configured peer's durable request must not retain its run-local
            // connection id. The stable configured publisher is the only
            // identity that remains meaningful when the restore fact is
            // replayed.
            Event::ToolRequest(_) => peer_context
                .extension
                .as_ref()
                .map(|extension| {
                    tau_core::PersistedEventSource::Extension(extension.publisher.clone())
                })
                .or_else(|| {
                    source
                        .cloned()
                        .map(tau_core::PersistedEventSource::Connection)
                }),
            _ => source
                .cloned()
                .map(tau_core::PersistedEventSource::Connection),
        };
        if let Some((cid, agent_prompt_id)) = sync_head_for.as_ref().and_then(|sync| {
            sync.completion().and_then(|completion| match completion {
                AgentPublishCompletion::UncertainSupersession {
                    agent_prompt_id, ..
                } => Some((sync.cid.clone(), agent_prompt_id.clone())),
                _ => None,
            })
        }) && {
            let exact_event = self
                .prompt_coordination
                .prompt_runtime
                .pending_uncertain_supersessions
                .get(&cid)
                .is_some_and(|pending| event == pending.terminal.event());
            !exact_event || !self.uncertain_supersession_is_eligible(&cid, &agent_prompt_id)
        } {
            let old_owner_exists = self.uncertain_supersession_owner_exists(&cid, &agent_prompt_id);
            if !old_owner_exists {
                self.prompt_coordination
                    .prompt_runtime
                    .pending_uncertain_supersessions
                    .remove(&cid);
            } else if let Some(owner) = self
                .prompt_coordination
                .prompt_runtime
                .pending_uncertain_supersessions
                .get_mut(&cid)
            {
                owner.phase = UncertainSupersessionPhase::Ready;
            }
            return;
        }
        // Recheck only the live main restriction. The two projections were
        // both made from the originating prompt's grants. Keep the original
        // approved event and reducer intact until one interpretation admits.
        let vetoed_terminal = sync_head_for.as_ref().and_then(|sync| {
            let Some(AgentPublishCompletion::GatedFinal {
                trailer_admission: Some(admission),
                ..
            }) = sync.completion()
            else {
                return None;
            };
            (!self.has_canonical_main_authority(&sync.cid))
                .then(|| Event::ProviderResponseFinished(admission.vetoed_response.clone()))
        });
        // Selection can change during interception, and earlier retries in
        // this very wake can advance the same branch. Park without attempting
        // admission or changing the selected terminal's classification.
        let parent_for_fold = if let Some(sync) = sync_head_for.as_ref()
            && let Some(id) = super::retained_tool_terminal::live_tool_source_id(&event)
        {
            if self.wait_tool_call_ref(&sync.cid, id).is_none() {
                // Direct, untracked facts have no live source owner to park.
                parent_for_fold
            } else if let Some(parent) = self.tool_source_parent(&sync.cid, id) {
                if self.reject_background_media(&sync.cid, parent, &event) {
                    return;
                }
                parent
            } else {
                self.park_tool_output_lane(id);
                self.retain_rejected_tool_terminal(Some(sync), &event, parent_for_fold, source);
                return;
            }
        } else {
            parent_for_fold
        };
        if let Event::AgentInitializationContextSet(context) = &event
            && !self.discovery_install_is_current(context)
        {
            return;
        }
        let semantic_persist_started = Instant::now();
        let append_result = self.persist_semantic_event(
            persistence_source,
            vetoed_terminal.as_ref().unwrap_or(&event),
            persist,
            parent_for_fold,
            sync_head_for.as_ref(),
            recorded_at,
        );
        commit_timing.semantic_persist = semantic_persist_started.elapsed();
        if let Some(timing) = prompt_acceptance.as_mut() {
            timing.set_semantic_admission_fold(commit_timing.semantic_persist);
        }
        let append_outcome = match append_result {
            Ok(append_outcome) => append_outcome,
            Err(error) => {
                // Queued assignments can compete for the last slot. Consume the
                // pending control only on the actual store rejection, before
                // the generic post-publication fallback runs.
                if let Event::SessionPeerLaneChanged(change) = &event
                    && let HarnessError::SessionStore(store) = &error
                    && store.is_peer_lane_limit()
                {
                    self.finish_peer_lane(
                        change,
                        Err("peer lane limit reached; clear or replace an existing rule"),
                    );
                }
                if let Event::ToolStarted(start) = &event {
                    if matches!(
                        &error,
                        HarnessError::SessionStore(tau_core::SessionStoreError::Persistence(
                            tau_core::PersistenceAdmissionError::Full
                        ))
                    ) && self.retain_full_tool_start(
                        source,
                        peer_context,
                        sync_head_for.as_ref(),
                        start,
                    ) {
                        return;
                    }
                    self.reject_invalid_start(peer_context);
                }
                if let Event::AgentMetadataSet(set) = &event {
                    self.reject_metadata_set(
                        peer_context.metadata_requester.as_deref(),
                        set,
                        error.to_string(),
                    );
                }
                let rejected_operator_unload = matches!(&event, Event::SessionAgentUnloaded(unloaded)
                        if self.agent_runtime.agent_registry.pending_operator_unloads
                            .contains_key(&unloaded.agent_id));
                if let Event::SessionAgentUnloaded(unloaded) = &event {
                    self.reject_pending_operator_unload(unloaded);
                }
                if let Some(call_id) = canonical_tool_terminal_call_id(&event)
                    && let Some(pending) = self
                        .tool_routing
                        .tool_runtime
                        .pending_terminal_observations
                        .get_mut(call_id)
                {
                    pending.append_rejected = true;
                }
                let capacity_full = matches!(
                    &error,
                    HarnessError::AgentStore(tau_core::AgentStoreError::Persistence(
                        tau_core::PersistenceAdmissionError::Full
                    ))
                );
                if capacity_full {
                    self.retain_full_archive_locator(&event, sync_head_for.as_ref());
                    self.retain_full_placeholder(&event, source);
                }
                if let Event::AgentTimerPresetsApplied(applied) = &event {
                    self.session_runtime.publishing_timer_presets = false;
                    self.session_runtime.retry_timer_presets = capacity_full;
                    if !capacity_full {
                        self.session_runtime.pending_timer_presets.clear();
                        self.runtime_io.bus.publish(HarnessOutputMessage::deliver(
                            Event::AgentTimerPresetsAbandoned(
                                tau_proto::timer_preset::AgentTimerPresetsAbandoned {
                                    session_id: applied.session_id.clone(),
                                    agent_id: applied.agent_id.clone(),
                                },
                            ),
                        ));
                    }
                }
                commit_timing.result = CommitEventTimingResult::SemanticPersistError;
                if let Some(timing) = prompt_acceptance.take() {
                    timing.finish(PromptAcceptanceTerminal::SemanticAdmissionRejected);
                }
                let held_retry = capacity_full && self.park_capacity_blocked_provider_retry(&event);
                if !held_retry {
                    self.rollback_rejected_activation_successor(&event);
                }
                if capacity_full {
                    if !held_retry {
                        self.retain_admission_rejected_activation_successor(&event);
                    }
                    self.retain_capacity_rejected_discovery_install(&event);
                } else if let Event::AgentInitializationContextSet(context) = &event {
                    self.reject_operator_discovery(context, &error.to_string());
                }
                self.rollback_rejected_ui_compaction_acceptance(&event);
                self.retain_rejected_ui_boundary_fact(&event);
                self.clear_rejected_eager_compaction_start(&event);
                // Rollback may publish a new terminal for this call inline.
                // Only that terminal can own a retry once the cancellation
                // loses its claim.
                if !self.rollback_failed_wait_compaction_terminal(&event) {
                    self.retain_rejected_agent_publish(
                        sync_head_for.as_ref(),
                        &event,
                        parent_for_fold,
                        source,
                    );
                }
                if !matches!(
                    sync_head_for
                        .as_ref()
                        .and_then(ConversationHeadSync::completion),
                    Some(AgentPublishCompletion::OutputLengthDormantRepair { .. })
                ) {
                    self.retain_rejected_outer_turn_finish(&event);
                }
                let rejected_failed_start_unload = matches!(
                    &event,
                    Event::SessionAgentUnloaded(unloaded)
                        if self
                            .agent_runtime
                            .agent_registry
                            .stopped_ids
                            .contains(&unloaded.agent_id)
                );
                if !rejected_failed_start_unload
                    && !rejected_operator_unload
                    && peer_context.reload.is_none()
                    && semantic_event_router::session_membership_id_for_event(&event).is_some_and(
                        |session_id| session_id == self.session_runtime.current_session_id,
                    )
                {
                    self.agent_runtime.agent_registry.roster_valid = false;
                }
                tracing::warn!(
                    target: "tau_harness",
                    event = %event.name(),
                    %error,
                    "dropping event rejected by session store"
                );
                let reason = format!("event {} rejected by session store: {error}", event.name());
                if start_owner.is_none()
                    && peer_context.reload.is_none()
                    && let Event::SessionAgentLoaded(load) = &event
                {
                    self.reject_first_agent_load(load, &reason);
                }
                match ui_interaction.take() {
                    Some(owner) if matches!(&event, Event::AgentHeadMoved(_)) => {
                        self.reject_ui_interaction(*owner, &reason);
                    }
                    owner => {
                        if let Some(owner) = owner {
                            self.reject_ui_interaction(
                                *owner,
                                "failed to record visible UI interaction",
                            );
                        }
                        self.emit_harness_failure(&reason);
                    }
                }
                self.fail_pending_external_receive(
                    &event,
                    "peer receive projection failed to persist",
                    tau_proto::ExternalAgentMessageFailure::Rejected,
                );
                if sync_head_for
                    .as_ref()
                    .is_some_and(|sync| sync.prompt_dispatch().is_some())
                {
                    self.fail_prompt_dispatch_continuation(
                        sync_head_for.as_ref(),
                        "compact prompt materialization failed to commit",
                    );
                }
                if let Some(completion) = watch_retirement.as_ref() {
                    self.finish_watch_retirement_delivery(completion, false);
                }
                if let Some(owner) = start_owner.take() {
                    if matches!(&event, Event::AgentStartFailed(_))
                        && owner.expected_phase == StartPhase::ClosingFailure
                    {
                        self.retain_start_terminal(event, owner);
                        return;
                    }
                    let reason = match (event, capacity_full) {
                        (Event::AgentInferenceDispatchStarted(_), _) => {
                            tau_proto::AgentStartFailure::DispatchRejected
                        }
                        (_, true) => tau_proto::AgentStartFailure::StorageAdmission,
                        _ => tau_proto::AgentStartFailure::CreationWorker,
                    };
                    self.reject_start_phase(owner, reason);
                }
                return;
            }
        };
        let vetoed = vetoed_terminal.is_some();
        if let Some(terminal) = vetoed_terminal {
            event = terminal;
        }
        if let Some(sync) = sync_head_for.as_mut()
            && let Some(PostCommitContinuation::AgentPublish(completion)) = &mut sync.continuation
            && let AgentPublishCompletion::GatedFinal {
                trailer_admission,
                disposition,
                response_trailers,
                ..
            } = completion.as_mut()
            && let Some(admission) = trailer_admission.take()
            && let Event::ProviderResponseFinished(response) = &event
        {
            if vetoed {
                *disposition = admission.vetoed_disposition;
                *response_trailers = admission.vetoed_trailers;
            }
            let bounded_failure = vetoed && admission.size_choice.is_some();
            if let Some(size_choice) = admission.size_choice {
                self.finish_sized_trailer_choice(&sync.cid, response, bounded_failure, size_choice);
            }
            if let Some(effects) = admission.effects
                && matches!(disposition, GatedFinalDisposition::Accept { .. })
            {
                let settles_turn = if vetoed {
                    effects.vetoed_settles_turn
                } else {
                    effects.allowed_settles_turn
                };
                if settles_turn {
                    self.prepare_terminal_notice_state(
                        &sync.cid,
                        !bounded_failure,
                        effects.context_size_alerts,
                    );
                }
                self.apply_automatic_compaction_preparation(
                    &sync.cid,
                    if vetoed {
                        effects.vetoed
                    } else {
                        effects.allowed
                    },
                );
            }
        }
        if let Event::SessionAgentUnloaded(unloaded) = &event
            && self
                .agent_runtime
                .agent_registry
                .pending_operator_unloads
                .contains_key(&unloaded.agent_id)
        {
            self.clear_cache_refreshes(tau_proto::ProviderCacheRefreshCancelReason::AgentUnloaded);
        }
        let seq = self.runtime_io.event_log.reserve_seq();
        #[cfg(test)]
        {
            let raw_observer_projection = event.clone();
            provider_report_ownership::observe_raw_projection(&event, &raw_observer_projection);
            self.runtime_io.event_log.record_for_test(
                seq,
                recorded_at,
                source_id.clone(),
                raw_observer_projection,
            );
        }
        #[cfg(not(test))]
        let _ = seq;
        let debug_log_started = Instant::now();
        let skip_debug_log = peer_context.suppress_debug
            || self.suppress_event_debug(&event, sync_head_for.as_ref());
        if !skip_debug_log && let Some(log) = &mut self.runtime_io.debug_log {
            let result = log.log_published_event_with_sensitivity(
                source_id.as_ref(),
                &event,
                recorded_at,
                peer_context.debug_sensitivity,
            );
            self.observe_debug_log_result(result);
        }
        commit_timing.debug_log = debug_log_started.elapsed();
        if let Some(timing) = prompt_acceptance.as_mut() {
            timing.set_debug_record_admission(commit_timing.debug_log);
        }
        if let Event::SessionAgentLoaded(loaded) = &event
            && loaded.session_id == self.session_runtime.current_session_id
        {
            if let Some(reload) = &peer_context.reload {
                self.adopt_committed_reload(reload);
            }
            self.observe_imported_native_history(&loaded.agent_id);
            self.agent_runtime
                .agent_registry
                .roster_loaded
                .insert(loaded.agent_id.clone());
            self.agent_runtime
                .agent_registry
                .roster_ever_loaded
                .insert(loaded.agent_id.clone());
            if !loaded.ephemeral {
                self.agent_runtime
                    .agent_registry
                    .roster_durable_ever_loaded
                    .insert(loaded.agent_id.clone());
            }
        } else if let Event::SessionAgentUnloaded(unloaded) = &event
            && unloaded.session_id == self.session_runtime.current_session_id
        {
            self.retire_agent_routes(&unloaded.agent_id);
            self.agent_runtime
                .agent_registry
                .roster_loaded
                .remove(&unloaded.agent_id);
        }
        if let Event::AgentPromptStarted(prompt) = &event {
            self.note_agent_prompt_started(prompt);
        }
        if let Some(sync) = sync_head_for.as_ref()
            && let Some(c) = self.agent_runtime.agent_registry.agents.get_mut(&sync.cid)
        {
            if append_outcome.is_some()
                && matches!(
                    &event,
                    Event::AgentPromptSubmitted(_) | Event::AgentPromptSteered(_)
                )
                && let Some(pivot) = sync.completion().and_then(AgentPublishCompletion::pivot)
            {
                c.execution.loop_guard.mark_breaker_dispatched(pivot);
            }
            if matches!(sync.continuation, Some(PostCommitContinuation::ExecReset))
                && append_outcome.is_some()
            {
                self.runtime_io.codemode.commit_reset_notice(&sync.cid);
            }
            if matches!(
                &event,
                Event::AgentHeadMoved(_)
                    | Event::AgentOuterTurnStarted(_)
                    | Event::AgentStandaloneCompactionStarted(_)
                    | Event::AgentManualCompactionRequested(_)
            ) || append_outcome
                .as_ref()
                .is_some_and(|outcome| outcome.folded_node_id.is_some())
            {
                c.turn.idle_compaction = None;
            }
            if let Event::AgentPromptSteered(tau_proto::AgentPromptSteered {
                submission_source: tau_proto::PromptSubmissionSource::HarnessInternal,
                trusted_internal_spans,
                text,
                ..
            })
            | Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
                submission_source: tau_proto::PromptSubmissionSource::HarnessInternal,
                trusted_internal_spans,
                text,
                ..
            }) = &event
                // An open inference or tool round may defer the context node
                // even though the journal now owns the accepted prompt.
                && append_outcome.is_some()
                && trusted_internal_spans.iter().any(|span| {
                    span.envelope == Some(tau_proto::SemanticEnvelope::StatusReminder)
                        && span.authority == tau_proto::ContextAuthority::System
                         && matches!(
                             text.get(span.start as usize..span.end as usize),
                             Some(STATUS_REMINDER | WORKING_FINAL_STATUS_REMINDER | UNREPORTED_FINAL_STATUS_REMINDER)
                         )
                })
            {
                c.turn.work_status.record_reminder_delivery();
            }
            if let Event::ProviderResponseFinished(response) = &event
                && c.dispatch
                    .inline_compaction
                    .as_ref()
                    .and_then(|inline| inline.attempt.as_ref())
                    == Some(&response.agent_prompt_id)
            {
                c.dispatch.inline_compaction = None;
            }
            match (&event, append_outcome.as_ref()) {
                (Event::AgentHeadMoved(moved), _) => {
                    c.dispatch.invalidate_inline_compaction();
                    c.identity.head = moved.head.as_option();
                    c.execution.result_dedup.invalidate_active_transcript();
                    c.identity.branch_generation = c.identity.branch_generation.saturating_add(1);
                    c.execution.loop_guard.invalidate_branch();
                    c.dispatch.pending_prompts.retain(|prompt| {
                        !prompt.is_loop_guard()
                            && prompt.source != PendingPromptSource::TurnAdvisory
                    });
                }
                (_, Some(outcome)) if outcome.folded_node_id.is_some() => {
                    // Only advance the agent's own branch cursor when
                    // the event produced a tree node. `tree.head()` is the
                    // *global* write cursor and may sit on a sibling
                    // agent's last fold; syncing to it after a
                    // non-folding event (e.g. `ProviderResponseFinished` with
                    // only tool calls) would graft this agent's next
                    // tool request onto the wrong branch and produce orphan
                    // ToolUse blocks downstream.
                    c.identity.head = outcome.selected_head_id;
                    // Keep the dedup map's "built for" cursor in lockstep with
                    // ordinary linear extensions. The dedup-decision path
                    // already inserted any new (hash, call_id) entry before
                    // publication, so the map matches a rebuild at the new
                    // head. Compaction is the exception: it changes the logical
                    // provider window without removing physical ancestry, so
                    // invalidate and rebuild from the surviving transcript.
                    //
                    // We pass *every* fold through this hook, including ones
                    // that didn't touch the dedup map (a user message from
                    // session re-init or a message projection).
                    // [`ResultDedupMap::note_head_advanced_to`] guards
                    // against the dangerous case — `built_for == None` plus a
                    // non-dedup-eligible fold — by skipping the bump, so the
                    // rebuild still triggers on the next dedup intake. Don't
                    // gate this call on the event variant: that would re-couple
                    // `commit_event` to per-tool semantics that the dedup
                    // module deliberately owns.
                    if matches!(&event, Event::AgentCompacted(_)) {
                        c.execution.result_dedup.invalidate_active_transcript();
                    } else if let Some(node_id) = outcome.selected_head_id {
                        c.execution.result_dedup.note_head_advanced_to(node_id);
                    }
                }
                _ => {}
            }
        }
        let commits_inference_activation = matches!(
            event,
            Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
                inference_activation: true,
                ..
            }) | Event::AgentUserMessageInjected(tau_proto::AgentUserMessageInjected {
                inference_activation: true,
                ..
            }) | Event::AgentPromptSteered(tau_proto::AgentPromptSteered {
                inference_activation: true,
                ..
            })
        );
        if matches!(
            &event,
            Event::AgentPromptSteered(tau_proto::AgentPromptSteered {
                internal_kind: Some(tau_proto::InternalPromptKind::OutputLengthContinuation),
                ..
            })
        ) && let Some(through) = append_outcome
            .as_ref()
            .and_then(|outcome| outcome.folded_node_id)
            .map(tau_proto::AgentHead::Node)
            && let Some(sync) = sync_head_for.as_ref()
            && !matches!(
                sync.completion(),
                Some(AgentPublishCompletion::OutputLengthDormantRepair { .. })
            )
            && let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&sync.cid)
            && matches!(
                agent.turn.output_length_continuation,
                path_crate_agent::OutputLengthContinuationState::Planned(_)
            )
        {
            let path_crate_agent::OutputLengthContinuationState::Planned(plan) =
                std::mem::take(&mut agent.turn.output_length_continuation)
            else {
                unreachable!("matched planned output-length continuation");
            };
            agent.turn.output_length_continuation =
                path_crate_agent::OutputLengthContinuationState::OwnerReady(
                    path_crate_agent::OutputLengthContinuationDispatch { plan, through },
                );
        }
        if commits_inference_activation
            && let Some(sync) = sync_head_for.as_ref()
            && let Some(outcome) = append_outcome.as_ref()
            && let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&sync.cid)
        {
            let live_completion = matches!(
                sync.tool_prompt,
                Some(crate::agent::ToolPromptProvenance::LiveCompletion)
            );
            agent
                .dispatch
                .prompt_triggers
                .prompts
                .push((outcome.seq, live_completion));
        }
        if commits_inference_activation
            && let Some(sync) = sync_head_for
                .as_ref()
                .filter(|sync| !sync.suppress_activation_dispatch)
        {
            let activation_through = append_outcome
                .as_ref()
                .and_then(|outcome| outcome.folded_node_id)
                .map(tau_proto::AgentHead::Node);
            if let Some(outcome) = append_outcome.as_ref() {
                self.enqueue_committed_activation_occurrence(
                    sync.cid.clone(),
                    outcome.seq,
                    activation_through,
                );
            }
        }
        let agent_publish_completion = sync_head_for
            .as_ref()
            .and_then(|sync| {
                sync.completion()
                    .cloned()
                    .map(|completion| (sync.cid.clone(), completion))
            })
            .map(|(cid, completion)| {
                let through = append_outcome
                    .as_ref()
                    .and_then(|outcome| outcome.folded_node_id)
                    .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node);
                (cid, completion, through)
            });
        let bus_enqueue_started = Instant::now();
        let mut prompt_materialization_timing = matches!(event, Event::AgentPromptCreated(_))
            .then(|| {
                sync_head_for
                    .as_ref()
                    .and_then(ConversationHeadSync::prompt_dispatch)
                    .and_then(|authority| authority.materialization_timing.clone())
            })
            .flatten();
        let mut eligible_delivery_count = tau_core::DeliveryOutcomeCount::default();
        let prompt_provider_route = matches!(event, Event::AgentPromptCreated(_))
            .then(|| {
                sync_head_for
                    .as_ref()
                    .filter(|sync| {
                        sync.prompt_dispatch_phase() == Some(PromptDispatchPhase::Delivery)
                    })
                    .and_then(ConversationHeadSync::prompt_dispatch)
                    .map(|continuation| continuation.provider_connection_id.clone())
            })
            .flatten();
        if let Some(provider_connection_id) = prompt_provider_route {
            if !self.prompt_publication_is_authorized(&event, sync_head_for.as_ref()) {
                self.fail_prompt_dispatch_continuation(
                    sync_head_for.as_ref(),
                    "prompt delivery authority changed before provider send",
                );
                return;
            }
            // Measure the exact final envelope before admitting it to the
            // shared writer. A bounded reader cannot recover from a
            // partial oversized frame, and that provider transport
            // is shared by all agents.
            let Some(execution_event) =
                self.provider_attempt_execution_event(&provider_connection_id, &event)
            else {
                self.fail_prompt_dispatch_continuation(
                    sync_head_for.as_ref(),
                    "provider attempt grant is no longer available",
                );
                return;
            };
            let mut provider_frame = peer_context.live_delivery(recorded_at, execution_event);
            if let Err(error) =
                super::oversized_delivery::check_provider_delivery(&mut provider_frame, &mut event)
            {
                if matches!(error, tau_proto::EncodeError::Io(e) if e.kind() == io::ErrorKind::FileTooLarge)
                {
                    let authority = sync_head_for
                        .as_ref()
                        .and_then(ConversationHeadSync::prompt_dispatch)
                        .expect("directed delivery requires prompt authority");
                    self.reject_oversized_provider_delivery(
                        &sync_head_for.as_ref().expect("authorized sync").cid,
                        authority,
                        &mut provider_frame,
                    );
                } else {
                    self.fail_prompt_dispatch_continuation(
                        sync_head_for.as_ref(),
                        "provider prompt could not be encoded; no model request was made",
                    );
                }
                return;
            }
            if let Event::AgentPromptCreated(prompt) = &event {
                self.preempt_cache_refresh_for_prompt(prompt);
                let model_info = self.provider_runtime.model_info.get(&prompt.model).cloned();
                self.provider_runtime.cache_residency.track_prompt(
                    provider_connection_id.clone(),
                    prompt,
                    model_info.as_ref(),
                );
            }
            // Provider-owned prompt execution is point-to-point: observers
            // still see the transient work envelope, but execution
            // clients do not all race to consume it. The owning
            // provider gets the exact same delivery payload via a
            // directed route so replay/live delivery metadata
            // matches the subscribed-provider path.
            let provider_frame =
                self.publish_provider_prompt_observers(source, provider_frame, || {
                    peer_context
                        .live_delivery(recorded_at, event_without_provider_image_bytes(&event))
                });
            let delivery =
                self.runtime_io
                    .bus
                    .send_to(&provider_connection_id, source, provider_frame);
            let prompt_copy_fanout = bus_enqueue_started.elapsed();
            match delivery {
                Ok(report) if !report.delivered_to.is_empty() => {
                    let dispatched_at = Instant::now();
                    if let Some(timing) = prompt_materialization_timing.take() {
                        timing.record(MaterializationStage::CopyFanout, prompt_copy_fanout);
                        timing.set_recipients(1);
                        timing.finish_success();
                    }
                    self.track_provider_prompt_request(
                        &event,
                        provider_connection_id,
                        dispatched_at,
                    );
                    self.observe_provider_switch(
                        sync_head_for.as_ref().expect("authorized prompt delivery"),
                    );
                }
                Ok(report) => {
                    if let Some(timing) = prompt_materialization_timing.take() {
                        timing.record(MaterializationStage::CopyFanout, prompt_copy_fanout);
                        timing.set_recipients(0);
                        timing.finish_failure();
                    }
                    tracing::warn!(
                        target: "tau_harness",
                        event = %event.name(),
                        provider_connection_id = %provider_connection_id,
                        ?report,
                        "provider prompt route did not deliver"
                    );
                    self.recover_failed_provider_prompt_route(
                        &event,
                        &provider_connection_id,
                        "no provider connection accepted the prompt",
                    );
                }
                Err(error) => {
                    if let Some(timing) = prompt_materialization_timing.take() {
                        timing.record(MaterializationStage::CopyFanout, prompt_copy_fanout);
                        timing.set_recipients(0);
                        timing.finish_failure();
                    }
                    tracing::warn!(
                        target: "tau_harness",
                        event = %event.name(),
                        provider_connection_id = %provider_connection_id,
                        %error,
                        "provider prompt route failed"
                    );
                    self.recover_failed_provider_prompt_route(
                        &event,
                        &provider_connection_id,
                        &error.to_string(),
                    );
                }
            }
        } else if matches!(event, Event::AgentPromptCreated(_)) {
            // Provider prompts are never broadcast. A route can disappear while
            // PromptStarted/PromptCreated is parked in interception, after the
            // pre-materialization ownership check. Keep observer delivery, but
            // exclude every provider and fail the exact durable owner before
            // any remote client can see the request.
            let execution_kinds = [ClientKind::Provider];
            let admission_frame = peer_context.live_delivery(recorded_at, event.clone());
            self.runtime_io
                .bus
                .publish_event_from_excluding_kinds_lazy_without_report(
                    source,
                    admission_frame,
                    &execution_kinds,
                    || {
                        peer_context
                            .live_delivery(recorded_at, event_without_provider_image_bytes(&event))
                    },
                );
            let prompt_copy_fanout = bus_enqueue_started.elapsed();
            if let Some(timing) = prompt_materialization_timing.take() {
                timing.record(MaterializationStage::CopyFanout, prompt_copy_fanout);
                timing.set_recipients(0);
                timing.finish_failure();
            }
            let unavailable_route = tau_proto::ConnectionId::parse("unavailable-model-route")
                .expect("fixed unavailable route must satisfy the connection identifier grammar");
            self.recover_failed_provider_prompt_route(
                &event,
                &unavailable_route,
                "captured provider-qualified model has no route",
            );
        } else if matches!(
            event,
            Event::ProviderToolResult(_) | Event::ToolResult(_) | Event::ToolBackgroundResult(_)
        ) {
            let observer_frame =
                peer_context.live_delivery(recorded_at, event_without_provider_image_bytes(&event));
            // Raw provider and generic result data is not a UI payload. UIs
            // receive the separately published payload-free display projection.
            self.runtime_io
                .bus
                .publish_from_excluding_kinds_without_report(
                    source,
                    observer_frame,
                    &[ClientKind::Ui],
                );
        } else {
            let mut observer_frame =
                peer_context.live_delivery(recorded_at, event_without_provider_image_bytes(&event));
            if let HarnessOutputMessage::Deliver(delivery) = &mut observer_frame {
                delivery.agent_observation = append_outcome
                    .as_ref()
                    .map(|o| o.observation_id)
                    .or(peer_context.derived_agent_observation);
            }
            if let Event::AgentPromptStarted(started) = &event
                && let Some(sync) = sync_head_for.as_ref()
                && let Some(agent) = self.agent_runtime.agent_registry.agents.get(&sync.cid)
                && let tau_proto::HarnessOutputMessage::Deliver(delivery) = &mut observer_frame
            {
                delivery.prompt_trigger_fresh = Some(
                    agent.dispatch.prompt_triggers.fresh_prompt.as_ref()
                        == Some(&started.agent_prompt_id),
                );
            }
            if let Event::SessionStarted(started) = &event {
                let report = self.runtime_io.bus.publish_from(source, observer_frame);
                self.bind_startup_subscribers(started, report.delivered_to);
            } else if let Event::ToolStarted(start) = &event {
                let owner = self
                    .tool_routing
                    .tool_runtime
                    .pending_tool_providers
                    .get(&start.call_id)
                    .cloned();
                let routed = tau_core::RoutedFrame::new(source.cloned(), observer_frame)
                    .with_tool_start_owner(owner);
                self.runtime_io
                    .bus
                    .publish_routed_without_report(routed, &[]);
            } else if prompt_acceptance.is_some() {
                let delivery_count = self
                    .runtime_io
                    .bus
                    .publish_from_excluding_kinds_with_delivery_count(source, observer_frame, &[]);
                eligible_delivery_count = delivery_count;
            } else {
                self.runtime_io
                    .bus
                    .publish_from_excluding_kinds_without_report(source, observer_frame, &[]);
            }
        }
        if let Event::AgentPromptCreated(prompt) = &event {
            self.prompt_coordination
                .prompt_runtime
                .pending_dispatches
                .remove(&prompt.agent_prompt_id);
        }
        commit_timing.bus_enqueue = bus_enqueue_started.elapsed();
        if let Some(mut timing) = prompt_acceptance.take() {
            timing.set_bus_admission(commit_timing.bus_enqueue, eligible_delivery_count);
            timing.finish(PromptAcceptanceTerminal::Accepted);
        }
        let post_commit_started = Instant::now();
        // A head move can retry an approved publication and drain another
        // navigation during its reactions. Reply in commit order, before
        // that nested move can send its own success.
        if matches!(event, Event::AgentHeadMoved(_))
            && let Some(owner) = ui_interaction.take()
        {
            self.commit_ui_interaction(*owner, &event);
        }
        self.observe_completed_visible_response(&event);
        // Observe commit order before continuations can publish nested facts.
        // Otherwise a tool response could see its own message receipt and be
        // mistaken for the later sender terminal by the crash-cut fixture.
        #[cfg(feature = "output-length-test-barrier")]
        let typed_receipt_cut = crate::output_length_test_barrier::observe_typed_receipt(&event);
        // A committed acceptance makes its reserved placeholder addressable.
        // First-party `agent_start` reacts below by installing a watch, so
        // expose that post-commit state before invoking internal tool
        // handlers.
        let acceptance_successor = if matches!(event, Event::StartAgentAccepted(_))
            && let Some(owner) = start_owner.take()
        {
            self.commit_start_phase(owner, &event, append_outcome.as_ref())
        } else {
            None
        };
        self.runtime_io.codemode.observe(&event);
        if let Err(error) = self.dispatch_internal_tool_event(&event) {
            self.emit_harness_failure(&format!("internal tool event handler failed: {error}"));
        }
        if let Some((event, owner)) = acceptance_successor {
            self.enqueue_start_phase(event, true, false, owner);
        }
        if Self::is_provider_execution_report(&event) {
            // Raw report persistence/debug/observer work above already owns its
            // independent projection. No generic post-commit reaction below
            // consumes provider report payloads. Move the remaining event into
            // canonical derivation so large deltas and terminal output do not
            // cross this boundary through another deep clone.
            self.process_committed_provider_execution_report(peer_context, event);
            commit_timing.post_commit = post_commit_started.elapsed();
            commit_timing.result = CommitEventTimingResult::Ok;
            return;
        }
        if let Some(ExecPublication::Request(intent)) = peer_context.exec.as_deref() {
            self.route_committed_exec_request(intent, &event);
        }
        self.process_committed_peer_event(source, peer_context, &event);
        self.replay_committed_agent_load(&event, persist);
        if let Some(owner) = start_owner.take()
            && let Some((event, owner)) =
                self.commit_start_phase(owner, &event, append_outcome.as_ref())
        {
            self.enqueue_start_phase(event, true, false, owner);
        }
        self.with_derived_publish_source(source.cloned(), |harness| {
            harness.react_to_committed_event(
                source,
                &event,
                append_outcome.as_ref(),
                peer_context.received_at,
                peer_context.tool_cancellation_expiry,
                sync_head_for
                    .as_ref()
                    .and_then(ConversationHeadSync::completion),
            );
        });
        if matches!(
            event,
            Event::ProviderResponseFinished(_)
                | Event::AgentPromptTerminated(_)
                | Event::ProviderAttemptFailed(_)
                | Event::ProviderToolResult(_)
                | Event::ProviderToolError(_)
                | Event::ToolCancelled(_)
        ) && let Some(sync) = sync_head_for.as_ref()
        {
            self.resume_parked_tool_output(&sync.cid);
        }
        if sync_head_for
            .as_ref()
            .is_some_and(|sync| sync.notify_watchers)
        {
            match &event {
                Event::AgentPromptSubmitted(submitted) if let Some(outcome) = &append_outcome => {
                    self.watch_direct_input_committed(&submitted.agent_id, outcome.seq, false);
                }
                Event::AgentPromptSteered(steered) if let Some(outcome) = &append_outcome => {
                    self.watch_direct_input_committed(&steered.agent_id, outcome.seq, true)
                }
                Event::ProviderResponseFinished(response)
                    if let Some(message) =
                        assistant_text_from_output_items(&response.output_items) =>
                {
                    if let Some(cid) =
                        self.runtime_agent_id_for_target_agent(Some(response.agent_id.as_str()))
                    {
                        self.notify_agent_watchers_about_response(&cid, message);
                    }
                }
                _ => {}
            }
        }
        if let Some((cid, completion, through)) = agent_publish_completion {
            #[cfg(feature = "output-length-test-barrier")]
            {
                use tau_core::DurabilityBarrierOutcome;

                use crate::output_length_test_barrier::{OutputLengthCommitCut, wait_and_reach};
                match &completion {
                    AgentPublishCompletion::OutputLengthContinuation { reducer, .. }
                        if matches!(
                            reducer.response.output_length_disposition,
                            tau_proto::OutputLengthDisposition::ContinuationPlanned { .. }
                        ) =>
                    {
                        wait_and_reach(
                            OutputLengthCommitCut::AfterPlannedResponse,
                            |timeout| match self.session_runtime.persistence_owner.as_ref() {
                                Some(owner) => owner.wait_for_latest_durability_for_test(timeout),
                                None => DurabilityBarrierOutcome::UnavailableOrFailed,
                            },
                            "planned-response persistence barrier timed out",
                        );
                    }
                    AgentPublishCompletion::OutputLengthSteer { .. } => {
                        wait_and_reach(
                            OutputLengthCommitCut::AfterContinuationSteer,
                            |timeout| match self.session_runtime.persistence_owner.as_ref() {
                                Some(owner) => owner.wait_for_latest_durability_for_test(timeout),
                                None => DurabilityBarrierOutcome::UnavailableOrFailed,
                            },
                            "continuation-steer persistence barrier timed out",
                        );
                    }
                    _ => {}
                }
            }
            // Interceptors may edit a prompt's context ID. Never apply an
            // output constraint to a different or uncorrelated occurrence.
            let mut completion = completion;
            completion.retain_matching_response_schema(&event);
            self.complete_agent_publish_with_event(&cid, completion, through, Some(&event));
        }
        #[cfg(feature = "output-length-test-barrier")]
        if let Some(cut) = typed_receipt_cut {
            use tau_core::DurabilityBarrierOutcome;

            crate::output_length_test_barrier::wait_and_reach(
                cut,
                |timeout| match self.session_runtime.persistence_owner.as_ref() {
                    Some(owner) => owner.wait_for_latest_durability_for_test(timeout),
                    None => DurabilityBarrierOutcome::UnavailableOrFailed,
                },
                "typed-receipt persistence barrier timed out",
            );
        }
        if let Some(completion) = watch_retirement.as_ref() {
            self.finish_watch_retirement_delivery(completion, true);
        }
        let prompt_materialization = sync_head_for.as_mut().and_then(|sync| {
            (sync.prompt_dispatch_phase() == Some(PromptDispatchPhase::Materialization)
                && matches!(event, Event::AgentPromptStarted(_)))
            .then(|| sync.continuation.take())
            .flatten()
        });
        if let Some(PostCommitContinuation::PromptMaterialization(continuation)) =
            prompt_materialization
        {
            let materialized_ordinary_inference =
                continuation.authority.started.operation == tau_proto::PromptOperation::Inference;
            let (prompt, authority) = continuation.into_delivery();
            let prompt = Event::AgentPromptCreated(prompt);
            let sync = sync_head_for.as_ref().expect("prompt sync exists");
            self.enqueue_publish(
                None,
                prompt,
                false,
                true,
                Some(ConversationHeadSync {
                    tool_prompt: None,
                    user_response_baseline: None,
                    cid: sync.cid.clone(),
                    agent_id: sync.agent_id.clone(),
                    session_generation: sync.session_generation,
                    fold_parent: None,
                    suppress_activation_dispatch: true,
                    continuation: Some(PostCommitContinuation::PromptDelivery(authority)),
                    notify_watchers: false,
                }),
            );
            if materialized_ordinary_inference {
                self.emit_agent_stats_updated(&sync.cid);
            }
        }
        self.complete_pending_external_receive(&event);
        self.complete_peer_review_update(&event);
        if let Some(owner) = ui_interaction.take() {
            self.commit_ui_interaction(*owner, &event);
        }
        commit_timing.post_commit = post_commit_started.elapsed();
        commit_timing.result = CommitEventTimingResult::Ok;
    }
}
