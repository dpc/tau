//! Owns the bound session's prompt entry, navigation, initialization, repair,
//! switching, and cold rehydration.
//!
//! Session-generation and replay cuts remain unchanged; compaction pipelines
//! remain outside this owner.

use std::path::Component;

use super::prompt_runtime_state::{
    PendingUncertainSupersession, UncertainInferenceTerminal, UncertainSupersessionPhase,
};
use super::*;
use crate::agent::{DeliverySchedule, PendingMessageIdentity};

mod restored_wait_receipts;

pub(super) const RESTORE_NOTICE_BODY_PREFIX: &str =
    "Previous session was interrupted and restored.";

pub(super) const CHANGED_SESSION_NOTICE_BODY: &str = "This existing agent was loaded into a different session. Session-scoped tool and extension state may have changed or may not carry over; inspect current tool state and recreate timers or other session-scoped setup if still needed.";

pub(super) fn restore_notice_prompt_for_elapsed_inner(elapsed: Option<Duration>) -> String {
    let timing = elapsed.map_or_else(
        || "The state of the world might have changed since the last session.".to_owned(),
        |elapsed| {
            format!(
                "{} since the last recorded session event, and the state of the world might have changed.",
                format_restore_notice_elapsed(elapsed)
            )
        },
    );
    format!(
        "{RESTORE_NOTICE_BODY_PREFIX} {timing} Session-scoped tool and extension state may also have changed; inspect current tool state and recreate timers or other session-scoped setup if still needed."
    )
}

pub(super) fn changed_session_notice_prompt() -> String {
    CHANGED_SESSION_NOTICE_BODY.to_owned()
}

pub(super) fn restore_notice_elapsed(
    last_recorded_at: Option<tau_proto::UnixMicros>,
    now: tau_proto::UnixMicros,
) -> Option<Duration> {
    let last = last_recorded_at?;
    if last.get() == 0 || now.get() < last.get() {
        return None;
    }
    Some(Duration::from_micros(now.get() - last.get()))
}

pub(super) fn format_restore_notice_elapsed(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    if seconds < 60 {
        return "Less than 1 minute has passed".to_owned();
    }

    let minutes = seconds / 60;
    if minutes < 60 {
        return format_elapsed_count(minutes, "minute");
    }

    let hours = minutes / 60;
    if hours < 24 {
        return format_elapsed_count(hours, "hour");
    }

    format_elapsed_count(hours / 24, "day")
}

pub(super) fn format_elapsed_count(count: u64, unit: &str) -> String {
    let suffix = if count == 1 { "" } else { "s" };
    let verb = if count == 1 { "has" } else { "have" };
    format!("{count} {unit}{suffix} {verb} passed")
}

pub(super) fn restored_tool_call_error_message(call_id: &ToolCallId) -> String {
    format!(
        "Tool call `{call_id}` was interrupted due to session restart. Side effects may have occurred."
    )
}

pub(super) fn restored_background_tool_call_error_message(call_id: &ToolCallId) -> String {
    format!(
        "Background tool call `{call_id}` was interrupted due to session restart. Side effects may have occurred."
    )
}

pub(super) fn extension_disconnected_tool_call_error_message(call_id: &ToolCallId) -> String {
    format!(
        "Tool call `{call_id}` was interrupted because extension disconnected. Side effects may have occurred."
    )
}

pub(super) fn extension_disconnected_background_tool_call_error_message(
    call_id: &ToolCallId,
) -> String {
    format!(
        "Background tool call `{call_id}` was interrupted because extension disconnected. Side effects may have occurred."
    )
}

/// One user-facing `:tree` prompt rewind anchor derived from durable prompt
/// provenance and resolved through the folded agent tree.
pub(super) struct PromptAnchorTarget<'a> {
    /// One-based prompt anchor shown to the user.
    pub(super) anchor: u64,
    /// Branch head selected when rewinding before this prompt.
    pub(super) head: AgentHead,
    /// Prompt node whose preview explains the anchor.
    pub(super) prompt_node: &'a tau_core::AgentNode,
}

/// Builds one-based prompt anchors from visible prompt-provenance events.
pub(super) fn prompt_anchor_targets<'a>(
    tree: &'a tau_core::AgentTree,
    agent_id: &tau_proto::AgentId,
    events: &[tau_core::PersistedAgentEvent],
) -> Vec<PromptAnchorTarget<'a>> {
    let mut replay = tau_core::AgentTree::from_events(agent_id.clone(), &[]);
    let mut anchors = Vec::new();
    for record in events {
        let is_anchor_event = is_prompt_anchor_event(agent_id, &record.event);
        let folded_node_id = replay
            .apply_persisted_record(record)
            .expect("loaded agent records already passed canonical replay validation");
        if !is_anchor_event {
            continue;
        }
        if let Some(prompt_node) = folded_node_id.and_then(|node_id| tree.node(node_id)) {
            anchors.push(PromptAnchorTarget {
                anchor: anchors.len() as u64 + 1,
                head: prompt_node
                    .parent_id
                    .map(AgentHead::Node)
                    .unwrap_or(AgentHead::Root),
                prompt_node,
            });
        }
    }
    anchors
}

/// Returns whether a durable event should receive a default `:tree` prompt
/// anchor.
///
/// Default anchors are intentionally provenance-based: visible prompts
/// submitted by the user, plus visible queued user prompts steered into an
/// in-flight turn. Synthetic injections, internal control prompts, compaction
/// triggers, and assistant/tool/message nodes remain reachable only through
/// explicit raw-node debug navigation.
pub(super) fn is_prompt_anchor_event(agent_id: &tau_proto::AgentId, event: &Event) -> bool {
    match event {
        Event::AgentPromptSubmitted(prompt) => {
            &prompt.agent_id == agent_id
                && prompt.originator.is_user()
                && !prompt.message_class.is_internal()
        }
        Event::AgentPromptSteered(steered) => {
            &steered.agent_id == agent_id && !steered.message_class.is_internal()
        }
        _ => false,
    }
}

/// Formats a branch head for concise user-facing navigation notices.
pub(super) fn format_agent_head(head: AgentHead) -> String {
    match head {
        AgentHead::Root => "root".to_owned(),
        AgentHead::Node(node_id) => format!("node {node_id}"),
    }
}

/// Runtime facts derived from one restored agent journal before the endpoint is
/// exposed to message and watch admission.
pub(super) struct RestoredAgentRuntime {
    /// Creation role when it remains available in current configuration.
    pub(super) role: Option<String>,
    /// Durable prompt owner, detached to `User` after terminal evidence.
    pub(super) originator: tau_proto::PromptOriginator,
    /// Default navigation mode reconstructed from durable ancestry.
    pub(super) navigation_mode: tau_proto::AgentNavigationMode,
    /// Durable parent identity for an outstanding parented request.
    pub(super) parent_agent: Option<tau_proto::AgentId>,
    /// Whether the immutable creator proves this was an `agent_start` tool
    /// worker.
    pub(super) tool_backed_start: bool,
    /// Whether every run-local route needed to resume the request is derivable.
    pub(super) resumable: bool,
}

/// Placement state for one activating prompt occurrence reconstructed from its
/// durable sequence during cold replay.
#[derive(Clone, Copy, Debug)]
pub(super) enum ReplayPromptActivationPlacement {
    /// Its marked inference owner has not closed, so no context node exists
    /// yet.
    Deferred,
    /// The occurrence has one materialized context node.
    Materialized(tau_proto::NodeId),
}

/// One payload-free prompt activation obligation reconstructed from the
/// journal.
#[derive(Clone, Copy, Debug)]
pub(super) struct ReplayPromptActivationOccurrence {
    /// Durable identity and ordering key for the exact activating occurrence.
    pub(super) source_seq: tau_core::PersistedAgentEventSeq,
    /// Either the occurrence's unique folded node or an explicit statement that
    /// its unresolved marked owner has not materialized that node yet.
    pub(super) placement: ReplayPromptActivationPlacement,
}

impl ReplayPromptActivationOccurrence {
    pub(super) fn node_id(self) -> Option<tau_proto::NodeId> {
        match self.placement {
            ReplayPromptActivationPlacement::Deferred => None,
            ReplayPromptActivationPlacement::Materialized(node_id) => Some(node_id),
        }
    }
}

pub(super) fn agent_initialization_id(
    runtime_id: &tau_proto::AccountingRuntimeId,
    session_generation: SessionGeneration,
    sequence: u64,
) -> tau_proto::AgentInitializationId {
    tau_proto::AgentInitializationId::parse(format!(
        "{}-{session_generation:016x}-{sequence:016x}",
        runtime_id.as_str(),
    ))
    .expect("Tau-generated agent initialization id must be valid")
}

impl Harness {
    /// Queues the durable activation owed by a committed restart failure.
    /// A later checkpoint consumes it; recreating this obligation after another
    /// crash never recreates the old provider request or its tool effects.
    pub(super) fn resume_interrupted_inference(&mut self, cid: &AgentId) {
        if self.restore_committed_provider_retry(cid) {
            return;
        }
        let checkpoint = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| agent.identity.agent_id.as_deref())
            .and_then(|id| self.session_runtime.agent_store.agent(id))
            .and_then(tau_core::AgentTree::pending_interrupted_inference)
            .cloned();
        let Some(checkpoint) = checkpoint else {
            return;
        };
        self.enqueue_committed_activation_dispatch(
            cid.clone(),
            Some(checkpoint.activation_cut),
            self.selected_head_for_agent(cid),
        );
    }

    /// Installs one retained, output-free failure for an eligible cold owner.
    /// Publication uses the same arbitration and admission retry as HumanUI
    /// supersession, but the canonical error retains a durable retry
    /// obligation.
    pub(super) fn stage_interrupted_inference(
        &mut self,
        cid: &AgentId,
        checkpoint: &tau_proto::AgentInferenceDispatchStarted,
    ) -> bool {
        let Some(agent) = self.agent_runtime.agent_registry.agents.get(cid) else {
            return false;
        };
        if !self
            .session_runtime
            .agent_store
            .agent(checkpoint.agent_id.as_str())
            .is_some_and(|tree| {
                tree.inference_checkpoint_allows_interrupted_retry(checkpoint)
                    && tree.is_ancestor_head(
                        checkpoint.through,
                        tree.head()
                            .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node),
                    )
            })
        {
            return false;
        }
        let response = ProviderResponseFinished {
            dispatch_to_first_semantic_us: None,
            compaction_input_bytes: None,
            interrupted_retry: true,
            accepted_trailer_text: Vec::new(),
            full_tool_call_displays: Vec::new(),
            streamed_tool_items: Vec::new(),
            final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
            agent_prompt_id: checkpoint.agent_prompt_id.clone(),
            agent_id: checkpoint.agent_id.clone(),
            output_items: Vec::new(),
            stop_reason: ProviderStopReason::Error,
            error: Some("Inference was interrupted by session restart; retrying from committed context. Partial streamed output is not a completed response.".to_owned()),
            failure_kind: None,
            error_category: None,
            context_limit_telemetry: None,
            recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
            output_length_disposition: tau_proto::OutputLengthDisposition::None,
            provider_attempt: tau_proto::ProviderAttempt::default(),
            automatic_compaction_decision: None,
            originator: agent.identity.originator.clone(),
            usage: None,
            estimated_api_cost_rates: None,
            estimated_api_cost_increment: None,
            compaction_original_input_tokens: None,
            compaction_output_tokens: None,
            backend: None,
            provider_response_id: None,
            ws_pool_delta: None,
        };
        self.prompt_coordination
            .prompt_runtime
            .pending_uncertain_supersessions
            .insert(
                cid.clone(),
                PendingUncertainSupersession {
                    terminal: UncertainInferenceTerminal::Interrupted(Box::new(response)),
                    phase: UncertainSupersessionPhase::Ready,
                },
            );
        true
    }

    #[cfg(test)]
    pub(super) fn submit_user_prompt(
        &mut self,
        session_id: SessionId,
        text: String,
    ) -> Result<PromptSubmission, HarnessError> {
        if session_id != self.session_runtime.current_session_id {
            let reason = format!(
                "harness is bound to session `{}`; prompt for `{}` rejected",
                self.session_runtime.current_session_id.as_str(),
                session_id.as_str()
            );
            return Ok(PromptSubmission::Rejected { reason });
        }
        let cid = self
            .agent_runtime
            .agent_registry
            .agents
            .iter()
            .find_map(|(cid, conv)| {
                (conv.identity.session_id == session_id
                    && conv.identity.originator.is_user()
                    && conv.identity.agent_id.is_some())
                .then_some(cid.clone())
            })
            .map(Ok)
            .unwrap_or_else(|| {
                let role = self.config.selected_role.clone();
                self.try_create_durable_user_agent(session_id.clone(), &role)
            })?;
        self.preempt_blocking_ext_side_agents(&session_id);
        if !self.session_initialized(&session_id)
            || (self.config.selected_model.is_none() && self.provider_runtime.model_info.is_empty())
            || !self.session_runtime.turn_state.is_idle()
            || !self.extensions_all_ready()
        {
            self.reset_loop_guard_for_progress(&cid);
            let activation = tau_proto::ObservationId::random();
            if let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
                let mut prompt = PendingPrompt::user(text);
                prompt.activation_observation = Some(activation);
                conv.dispatch.pending_prompts.push_back(prompt);
            }
            self.append_activation_queued(
                &cid,
                activation,
                tau_proto::ActivationKind::VisibleUser,
                None,
                None,
            );
            let (admitted_at, delayed) = self.arm_latest_user_prompt_delivery(&cid);
            if delayed {
                self.process_new_notification_delivery(admitted_at);
            } else {
                self.activate_waits_for(&cid, activation);
                self.try_advance_queue();
            }
            return Ok(PromptSubmission::Queued);
        }
        if self.dispatch_blocked_for(&cid) {
            self.reset_loop_guard_for_progress(&cid);
            let activation = tau_proto::ObservationId::random();
            if let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
                let mut prompt = PendingPrompt::user(text);
                prompt.activation_observation = Some(activation);
                conv.dispatch.pending_prompts.push_back(prompt);
            }
            self.append_activation_queued(
                &cid,
                activation,
                tau_proto::ActivationKind::VisibleUser,
                None,
                None,
            );
            let (admitted_at, delayed) = self.arm_latest_user_prompt_delivery(&cid);
            if delayed {
                self.process_new_notification_delivery(admitted_at);
            } else {
                self.activate_waits_for(&cid, activation);
                self.try_advance_queue();
            }
            return Ok(PromptSubmission::Queued);
        }
        let activation = tau_proto::ObservationId::random();
        self.append_activation_queued(
            &cid,
            activation,
            tau_proto::ActivationKind::VisibleUser,
            None,
            None,
        );
        let mut prompt = PendingPrompt::user(text);
        prompt.activation_observation = Some(activation);
        self.dispatch_prompt_for_agent(&cid, prompt)?;
        Ok(PromptSubmission::Dispatched)
    }

    pub(super) fn submit_prompt_to_agent(
        &mut self,
        session_id: SessionId,
        agent_id: &str,
        prompt: impl Into<PendingPrompt>,
    ) -> Result<PromptSubmission, HarnessError> {
        let prompt = prompt.into();
        if session_id != self.session_runtime.current_session_id {
            let reason = format!(
                "harness is bound to session `{}`; prompt for `{}` rejected",
                self.session_runtime.current_session_id.as_str(),
                session_id.as_str()
            );
            return Ok(PromptSubmission::Rejected { reason });
        }
        let Some(cid) = self
            .agent_runtime
            .agent_registry
            .agent_routes
            .get(agent_id)
            .cloned()
        else {
            return Ok(PromptSubmission::Rejected {
                reason: format!("unknown agent `{agent_id}`"),
            });
        };
        if self
            .agent_runtime
            .agent_registry
            .agents
            .get(&cid)
            .is_none_or(|agent| agent.dispatch.terminating)
        {
            let reason = format!("agent `{agent_id}` is terminating");
            return Ok(PromptSubmission::Rejected { reason });
        }
        if !self.session_initialized(&session_id)
            || (self.config.selected_model.is_none() && self.provider_runtime.model_info.is_empty())
            || !self.session_runtime.turn_state.is_idle()
            || !self.extensions_all_ready()
            || prompt.delivery_schedule.as_ref().is_some_and(|schedule| {
                !schedule.is_ready_at(self.notification_deadline_kind_for(&cid), Instant::now())
            })
        {
            let may_supersede_uncertain = matches!(
                prompt.submission_source,
                tau_proto::PromptSubmissionSource::HumanUi
            ) && prompt.creates_inference_activation()
                && !prompt.is_internal();
            let inference_activation = prompt.creates_inference_activation();
            let activation_kind = prompt.activation_kind();
            let activation = inference_activation.then(tau_proto::ObservationId::random);
            if !prompt.is_internal() {
                self.reset_loop_guard_for_progress(&cid);
            }
            let human_ui = matches!(
                prompt.submission_source,
                tau_proto::PromptSubmissionSource::HumanUi
            ) && !prompt.is_internal();
            if let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
                let mut queued_prompt = prompt.clone();
                queued_prompt.activation_observation = activation;
                conv.dispatch.pending_prompts.push_back(queued_prompt);
            }
            if let Some(activation) = activation {
                self.append_prompt_activation_queued(&cid, activation, activation_kind, &prompt);
            }
            let (admitted_at, delayed) = if human_ui || prompt.delivery_schedule.is_some() {
                self.arm_latest_user_prompt_delivery(&cid)
            } else {
                (Instant::now(), false)
            };
            self.publish_event(
                None,
                Event::AgentPromptQueued(AgentPromptQueued {
                    agent_id: crate::parse_agent_id(agent_id),
                    retain_on_user_cancel: prompt.is_output_length_continuation(),
                    text: prompt.text,
                    message_class: prompt.message_class,
                }),
            );
            if delayed {
                self.process_new_notification_delivery(admitted_at);
            } else if let Some(activation) = activation {
                self.activate_waits_for(&cid, activation);
            }
            if may_supersede_uncertain && !delayed {
                self.terminalize_uncertain_marked_owner_for_live_activation(&cid);
            }
            self.try_advance_queue();
            return Ok(PromptSubmission::Queued);
        }
        if self.dispatch_blocked_for(&cid) || prompt.expand_user_skill_on_dispatch {
            let may_supersede_uncertain = matches!(
                prompt.submission_source,
                tau_proto::PromptSubmissionSource::HumanUi
            ) && prompt.creates_inference_activation()
                && !prompt.is_internal();
            let inference_activation = prompt.creates_inference_activation();
            let activation_kind = prompt.activation_kind();
            let activation = inference_activation.then(tau_proto::ObservationId::random);
            if !prompt.is_internal() {
                self.reset_loop_guard_for_progress(&cid);
            }
            let human_ui = matches!(
                prompt.submission_source,
                tau_proto::PromptSubmissionSource::HumanUi
            ) && !prompt.is_internal();
            if let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
                let mut queued_prompt = prompt.clone();
                queued_prompt.activation_observation = activation;
                conv.dispatch.pending_prompts.push_back(queued_prompt);
            }
            if let Some(activation) = activation {
                self.append_prompt_activation_queued(&cid, activation, activation_kind, &prompt);
            }
            let (admitted_at, delayed) = if human_ui || prompt.delivery_schedule.is_some() {
                self.arm_latest_user_prompt_delivery(&cid)
            } else {
                (Instant::now(), false)
            };
            self.publish_event(
                None,
                Event::AgentPromptQueued(AgentPromptQueued {
                    agent_id: crate::parse_agent_id(agent_id),
                    retain_on_user_cancel: prompt.is_output_length_continuation(),
                    text: prompt.text,
                    message_class: prompt.message_class,
                }),
            );
            if delayed {
                self.process_new_notification_delivery(admitted_at);
            } else if let Some(activation) = activation {
                self.activate_waits_for(&cid, activation);
            }
            if may_supersede_uncertain && !delayed {
                self.terminalize_uncertain_marked_owner_for_live_activation(&cid);
            }
            self.try_advance_queue();
            return Ok(PromptSubmission::Queued);
        }
        let mut prompt = prompt;
        if prompt.creates_inference_activation() {
            let activation = tau_proto::ObservationId::random();
            self.append_prompt_activation_queued(
                &cid,
                activation,
                prompt.activation_kind(),
                &prompt,
            );
            prompt.activation_observation = Some(activation);
        }
        let trace_prompt_acceptance = matches!(
            prompt.submission_source,
            tau_proto::PromptSubmissionSource::HumanUi
        ) && !prompt.is_internal()
            && prompt.initial_prompt_correlation.is_none()
            && prompt.activation_observation.is_some();
        if trace_prompt_acceptance {
            self.dispatch_prompt_for_agent_with_acceptance_trace(&cid, prompt)?;
        } else {
            self.dispatch_prompt_for_agent(&cid, prompt)?;
        }
        Ok(PromptSubmission::Dispatched)
    }

    /// Cancel every in-flight non-tool extension side agent
    /// (idle-summary and friends) so the agent's single prompt slot
    /// is free for the incoming user turn. Delegate sub-agents are
    /// left alone — they're part of an active user turn already and
    /// cancelling them would orphan the parent's tool call.
    ///
    /// Side effects per matching conversation: clear in-flight
    /// state, drop the spid from `prompt_agents`, mark it
    /// canceled, and publish a terminal prompt lifecycle event. A
    /// targeted `UiCancelPrompt` event is then published so the
    /// agent's retry-sleep wakes and aborts whatever it's currently
    /// processing.
    pub(super) fn preempt_blocking_ext_side_agents(&mut self, session_id: &SessionId) {
        let to_cancel: Vec<(AgentId, SessionId, AgentPromptId, PromptOriginator)> = self
            .agent_runtime
            .agent_registry
            .agents
            .iter()
            .filter_map(|(cid, conv)| {
                if conv.identity.parent_tool_call_id.is_some() {
                    return None;
                }
                if !matches!(
                    conv.identity.originator,
                    tau_proto::PromptOriginator::Extension { .. }
                ) {
                    return None;
                }
                let in_flight = conv.dispatch.in_flight_prompt.clone().or_else(|| {
                    match &conv.dispatch.activation_dispatch {
                        path_crate_agent::ActivationDispatchState::ContextRecoveryClaimPending {
                            checkpoint,
                            ..
                        } => Some(checkpoint.agent_prompt_id.clone()),
                        _ => None,
                    }
                })?;
                Some((
                    cid.clone(),
                    conv.identity.session_id.clone(),
                    in_flight,
                    conv.identity.originator.clone(),
                ))
            })
            .collect();

        if to_cancel.is_empty() {
            return;
        }

        for (cid, prompt_session_id, spid, originator) in &to_cancel {
            let marked_owner = self
                .agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .and_then(|agent| agent.identity.agent_id.as_deref())
                .and_then(|agent_id| self.session_runtime.agent_store.agent(agent_id))
                .and_then(|tree| tree.marked_inference_through(spid))
                .is_some();
            if marked_owner {
                self.publish_prompt_terminated(
                    prompt_session_id.clone(),
                    spid.clone(),
                    AgentPromptTerminationReason::Canceled,
                    originator.clone(),
                );
                self.publish_event(
                    None,
                    Event::UiCancelPrompt(UiCancelPrompt {
                        session_id: session_id.clone(),
                        target_agent_id: self.target_agent_id_for_agent(cid),
                        agent_prompt_id: Some(spid.clone()),
                    }),
                );
                continue;
            }
            self.cancel_pending_context_claim(cid);
            self.cancel_running_compaction(cid, spid);
            self.prompt_coordination
                .prompt_runtime
                .semantic_output
                .remove(spid);
            self.prompt_coordination
                .canceled_prompts
                .insert(spid.clone());
            self.fail_pending_initial_prompts(
                cid,
                tau_proto::AgentPromptFailureStage::Canceled,
                "initial prompt was canceled",
            );
            if let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
                conv.dispatch.in_flight_prompt = None;
                conv.dispatch.pending_prompts.clear();
            }
            self.set_agent_turn_state(cid, AgentTurnState::Idle);
            self.release_start_agent_request(cid);
            self.publish_prompt_terminated(
                prompt_session_id.clone(),
                spid.clone(),
                AgentPromptTerminationReason::Canceled,
                originator.clone(),
            );
            self.remember_ephemeral_provider_prompt(spid);
            self.prompt_coordination.prompt_runtime.agents.remove(spid);
            self.prompt_coordination
                .prompt_runtime
                .operations
                .remove(spid);
            self.prompt_coordination
                .prompt_runtime
                .context_limits
                .remove(spid);
            self.prompt_coordination
                .prompt_runtime
                .context_size_alerts
                .remove(spid);
            self.prompt_coordination
                .prompt_runtime
                .compaction_policies
                .remove(spid);
            self.emit_info(&format!(
                "preempting side conv `{cid}` ({spid}) for incoming user prompt",
            ));
            // Targeted cancel per spid. A broadcast cancel
            // (`agent_prompt_id: None`) would also abort an
            // unrelated user/delegate prompt that happens to be
            // retry-sleeping on the agent side — the very prompt
            // we're trying to *unblock* by preempting these side
            // convs. Targeted form: the agent only aborts the
            // matching attempt, or records the spid in
            // `canceled_spids` if the prompt is still queued.
            self.publish_event(
                None,
                Event::UiCancelPrompt(UiCancelPrompt {
                    session_id: session_id.clone(),
                    target_agent_id: self.target_agent_id_for_agent(cid),
                    agent_prompt_id: Some(spid.clone()),
                }),
            );
        }
    }

    /// Render the selected agent tree as one user-facing multiline result.
    ///
    /// Bound-session-only: returns the existing refusal text when `session_id`
    /// does not match.
    pub(super) fn tree_request_result(
        &self,
        session_id: &SessionId,
        target_agent_id: Option<&str>,
    ) -> String {
        if session_id != &self.session_runtime.current_session_id {
            return format!(
                "tree request for `{}` ignored; harness is bound to `{}`",
                session_id.as_str(),
                self.session_runtime.current_session_id.as_str()
            );
        }
        let Some(cid) = self.runtime_agent_id_for_target_agent(target_agent_id) else {
            return "tree request ignored: unknown agent".to_owned();
        };
        let agent_id = self
            .target_agent_id_for_agent(&cid)
            .expect("agent has durable id");
        let parsed_agent_id = agent_id.clone();
        let events = match self.session_runtime.agent_store.agent_events(&agent_id) {
            Ok(events) => events,
            Err(error) => {
                return format!("tree request ignored: failed to load agent log: {error}");
            }
        };
        let lines: Vec<String> = match self.session_runtime.agent_store.agent(&agent_id) {
            Some(tree) if !tree.nodes().is_empty() => {
                let selected_head = self
                    .agent_runtime
                    .agent_registry
                    .agents
                    .get(&cid)
                    .and_then(|conv| conv.identity.head);
                let mut lines = Vec::new();
                let root_marker = if selected_head.is_none() { '*' } else { ' ' };
                lines.push(format!(
                    "  {:>3} {} before first prompt (root)",
                    0, root_marker
                ));
                lines.extend(
                    prompt_anchor_targets(tree, &parsed_agent_id, &events)
                        .into_iter()
                        .map(
                            |PromptAnchorTarget {
                                 anchor,
                                 head,
                                 prompt_node,
                             }| {
                                let marker = if !matches!(head, AgentHead::Root)
                                    && head.as_option() == selected_head
                                {
                                    '*'
                                } else {
                                    ' '
                                };
                                let preview = render_entry_preview(&prompt_node.entry);
                                format!("  {anchor:>3} {marker} before prompt  {preview}")
                            },
                        ),
                );
                lines
            }
            _ => {
                return format!("agent `{agent_id}` has no entries yet");
            }
        };
        lines.join("\n")
    }

    /// Validates a `UiNavigateTree` request against the bound session and
    /// resolves the durable agent-owned head-move target.
    pub(super) fn validate_navigate_tree_target(
        &mut self,
        client_id: &tau_proto::ConnectionId,
        session_id: &SessionId,
        target_agent_id: Option<&str>,
        target: UiTreeNavigationTarget,
    ) -> Option<(AgentId, tau_proto::AgentId, AgentHead)> {
        if session_id != &self.session_runtime.current_session_id {
            self.send_ui_error_response(
                client_id,
                format!(
                    "navigate ignored: harness is bound to `{}`",
                    self.session_runtime.current_session_id.as_str()
                ),
            );
            return None;
        }
        let Some(cid) = self.runtime_agent_id_for_target_agent(target_agent_id) else {
            self.send_ui_error_response(client_id, "navigate ignored: unknown agent");
            return None;
        };
        let agent_id = self
            .target_agent_id_for_agent(&cid)
            .expect("agent has durable id");
        let tree = self.session_runtime.agent_store.agent(agent_id.as_str());
        let events = match matches!(target, UiTreeNavigationTarget::PromptAnchor(_)).then(|| {
            self.session_runtime
                .agent_store
                .agent_events(agent_id.as_str())
        }) {
            Some(Ok(events)) => events,
            None => Vec::new(),
            Some(Err(error)) => {
                self.send_ui_error_response(
                    client_id,
                    format!("navigate ignored: failed to load agent log: {error}"),
                );
                return None;
            }
        };
        let head = match target {
            UiTreeNavigationTarget::Root => AgentHead::Root,
            UiTreeNavigationTarget::PromptAnchor(anchor) => {
                let Some(tree) = tree else {
                    self.send_ui_error_response(
                        client_id,
                        "navigate ignored: agent tree is not loaded",
                    );
                    return None;
                };
                let Some(target) = prompt_anchor_targets(tree, &agent_id, &events)
                    .into_iter()
                    .find(|candidate| candidate.anchor == anchor)
                else {
                    self.send_ui_error_response(
                        client_id,
                        format!("no prompt anchor `{anchor}` in agent tree"),
                    );
                    return None;
                };
                target.head
            }
            UiTreeNavigationTarget::Node(node_id) => {
                let valid = tree.and_then(|t| t.node(node_id)).is_some();
                if !valid {
                    self.send_ui_error_response(
                        client_id,
                        format!("no node `{}` in agent tree", node_id.get()),
                    );
                    return None;
                }
                AgentHead::Node(node_id)
            }
        };
        Some((cid, agent_id, head))
    }

    /// Publish the active session binding's terminal fact at most once.
    ///
    /// Returns whether this call admitted the terminal publication.
    pub(super) fn publish_current_session_shutdown(&mut self) -> bool {
        if self.session_runtime.shutdown_published {
            return false;
        }
        self.session_runtime.shutdown_published = true;
        self.publish_event(
            None,
            Event::SessionShutdown(tau_proto::SessionShutdown {
                session_id: self.session_runtime.current_session_id.clone(),
            }),
        );
        true
    }

    /// Publishes the fixed session's current directory projection.
    pub(super) fn publish_current_session_dir(&mut self) {
        self.publish_event(None, self.current_session_dir_event());
    }

    pub(crate) fn current_session_dir_event(&self) -> Event {
        let (path, status) = if self.session_runtime.storage_mode.is_ephemeral() {
            (
                PathBuf::from("<ephemeral>"),
                tau_proto::SessionDirStatus::Ephemeral,
            )
        } else {
            (
                self.sessions_dir()
                    .join(self.session_runtime.current_session_id.as_str()),
                session_dir_status_from_reason(self.session_runtime.current_session_start_reason),
            )
        };
        Event::HarnessSessionDir(tau_proto::HarnessSessionDir {
            session_id: self.session_runtime.current_session_id.clone(),
            path,
            status,
        })
    }

    pub(super) fn sessions_dir(&self) -> PathBuf {
        // The harness doesn't currently store the sessions dir directly;
        // derive it from the session store's location. SessionStore
        // exposes its root via the `sessions_dir()` accessor.
        self.session_runtime.store.sessions_dir().to_path_buf()
    }

    pub(super) fn loaded_agent_ids_for_session(
        &self,
        session_id: &SessionId,
    ) -> Vec<tau_proto::AgentId> {
        self.session_runtime
            .store
            .session(session_id.as_str())
            .map(|membership| membership.loaded_agents().into_iter().cloned().collect())
            .unwrap_or_default()
    }

    pub(super) fn agent_internal_prompt_already_persisted(
        &self,
        agent_id: &AgentId,
        text: &str,
    ) -> bool {
        self.session_runtime
            .agent_store
            .loaded_internal_prompt_matches(agent_id, |persisted| persisted == text)
            .unwrap_or(false)
    }

    pub(super) fn restore_notice_already_persisted(&self, session_id: &SessionId) -> bool {
        self.loaded_agent_ids_for_session(session_id)
            .into_iter()
            .any(|agent_id| {
                self.session_runtime
                    .agent_store
                    .loaded_internal_prompt_matches(&agent_id, is_restore_notice_prompt_text)
                    .unwrap_or(false)
            })
    }

    pub(super) fn last_recorded_session_event_at(
        &self,
        session_id: &SessionId,
    ) -> Option<tau_proto::UnixMicros> {
        self.loaded_agent_ids_for_session(session_id)
            .into_iter()
            .filter_map(|agent_id| match self.session_runtime.agent_store.agent_events(agent_id.as_str()) {
                Ok(events) => Some(events),
                Err(error) => {
                    tracing::warn!(target: "tau_harness", %agent_id, %error, "failed to load agent events while checking restored timestamps");
                    None
                }
            })
            .flatten()
            .filter_map(|entry| (entry.recorded_at.get() != 0).then_some(entry.recorded_at))
            .max_by_key(|recorded_at| recorded_at.get())
    }

    pub(super) fn queue_restore_notice_for_resumed_session(&mut self, session_id: &SessionId) {
        if session_id != &self.session_runtime.current_session_id {
            return;
        }
        if self.restore_notice_already_persisted(session_id) {
            self.prompt_coordination
                .pending_notices
                .restore_sessions
                .remove(session_id);
            return;
        }
        let last_recorded_at = self.last_recorded_session_event_at(session_id);
        self.prompt_coordination
            .pending_notices
            .restore_sessions
            .insert(session_id.clone(), last_recorded_at);
    }

    /// Stage a passive notice for this repair's owner. Consumption also checks
    /// the durable prompt history, so restarting before or after a fold is
    /// safe.
    pub(super) fn queue_background_repair_notice(&mut self, cid: &AgentId, call_id: &ToolCallId) {
        let Some(agent) = self.agent_runtime.agent_registry.agents.get(cid) else {
            return;
        };
        let Some(agent_id) = agent.identity.agent_id.clone() else {
            return;
        };
        let notices = self
            .prompt_coordination
            .pending_notices
            .restore_background_notices
            .entry((agent.identity.session_id.clone(), agent_id))
            .or_default();
        let notice = restored_background_tool_call_error_message(call_id);
        if !notices.contains(&notice) {
            notices.push(notice);
        }
    }

    pub(super) fn mark_tool_unavailable_for_notice(
        &mut self,
        internal_name: ToolName,
        visible_name: ToolName,
    ) {
        let internal_name = internal_name.into_string();
        if matches!(
            self.prompt_coordination
                .pending_notices
                .tool_availability
                .get(&internal_name),
            Some(PendingToolAvailabilityNotice::Unavailable { .. })
        ) {
            return;
        }
        if matches!(
            self.prompt_coordination
                .pending_notices
                .tool_availability
                .get(&internal_name),
            Some(PendingToolAvailabilityNotice::AvailableAgain { .. })
        ) {
            self.prompt_coordination
                .pending_notices
                .tool_availability
                .remove(&internal_name);
            return;
        }
        if self
            .prompt_coordination
            .pending_notices
            .unavailable_tools_delivered
            .contains_key(&internal_name)
        {
            return;
        }
        self.prompt_coordination
            .pending_notices
            .tool_availability
            .insert(
                internal_name,
                PendingToolAvailabilityNotice::Unavailable { visible_name },
            );
    }

    pub(super) fn mark_tool_available_for_notice(
        &mut self,
        internal_name: ToolName,
        visible_name: ToolName,
    ) {
        let internal_name = internal_name.into_string();
        if matches!(
            self.prompt_coordination
                .pending_notices
                .tool_availability
                .get(&internal_name),
            Some(PendingToolAvailabilityNotice::Unavailable { .. })
        ) {
            self.prompt_coordination
                .pending_notices
                .tool_availability
                .remove(&internal_name);
            return;
        }
        if self
            .prompt_coordination
            .pending_notices
            .unavailable_tools_delivered
            .contains_key(&internal_name)
        {
            self.prompt_coordination
                .pending_notices
                .tool_availability
                .insert(
                    internal_name,
                    PendingToolAvailabilityNotice::AvailableAgain { visible_name },
                );
        }
    }

    pub(super) fn take_pending_tool_availability_prompts_for_user_prompt(
        &mut self,
    ) -> Vec<PendingPrompt> {
        let pending =
            std::mem::take(&mut self.prompt_coordination.pending_notices.tool_availability);
        let mut prompts = Vec::new();
        for (internal_name, notice) in pending {
            match &notice {
                PendingToolAvailabilityNotice::Unavailable { visible_name } => {
                    self.prompt_coordination
                        .pending_notices
                        .unavailable_tools_delivered
                        .insert(internal_name, visible_name.clone());
                }
                PendingToolAvailabilityNotice::AvailableAgain { .. } => {
                    self.prompt_coordination
                        .pending_notices
                        .unavailable_tools_delivered
                        .remove(&internal_name);
                }
            }
            prompts.push(PendingPrompt::semantic(
                notice.prompt_text(),
                tau_proto::SemanticEnvelope::ToolAvailability,
            ));
        }
        prompts
    }

    /// Consume pending internal notices before the next real user prompt on the
    /// current session.
    pub(crate) fn take_pending_restore_prompts_for_user_prompt(
        &mut self,
        cid: &AgentId,
    ) -> Vec<PendingPrompt> {
        let Some((session_id, agent_id)) =
            self.agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .map(|conv| {
                    let agent_id = conv
                        .identity
                        .agent_id
                        .clone()
                        .unwrap_or_else(|| cid.clone());
                    (conv.identity.session_id.clone(), agent_id)
                })
        else {
            return Vec::new();
        };
        if session_id != self.session_runtime.current_session_id {
            return Vec::new();
        }

        let mut prompts = Vec::new();
        if self.restore_notice_already_persisted(&session_id) {
            self.prompt_coordination
                .pending_notices
                .restore_sessions
                .remove(&session_id);
        } else if let Some(last_recorded_at) = self
            .prompt_coordination
            .pending_notices
            .restore_sessions
            .remove(&session_id)
        {
            prompts.push(PendingPrompt::passive_restore_notice(
                restore_notice_prompt(last_recorded_at, tau_proto::UnixMicros::now()),
            ));
        }

        if let Some(notices) = self
            .prompt_coordination
            .pending_notices
            .restore_background_notices
            .remove(&(session_id.clone(), agent_id.clone()))
        {
            for notice in notices {
                if !self.agent_internal_prompt_already_persisted(&agent_id, &notice) {
                    prompts.push(PendingPrompt::passive_restore_notice(notice.to_string()));
                }
            }
        }
        if self
            .prompt_coordination
            .pending_notices
            .changed_session_agents
            .remove(&(session_id, agent_id))
        {
            prompts.push(PendingPrompt::semantic(
                changed_session_notice_prompt(),
                tau_proto::SemanticEnvelope::SessionNotice,
            ));
        }
        prompts.extend(self.take_pending_tool_availability_prompts_for_user_prompt());
        prompts
    }

    /// Consume passive background-completion notices before the next real user
    /// prompt. These notices are queued on live cancellation so a background
    /// placeholder has a visible terminal event, but they must not create a
    /// standalone automatic agent turn.
    pub(crate) fn take_passive_background_completion_prompts_for_user_prompt(
        &mut self,
        cid: &AgentId,
    ) -> Vec<PendingPrompt> {
        let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(cid) else {
            return Vec::new();
        };
        let mut prompts = Vec::new();
        let mut remaining =
            path_std_collections::VecDeque::with_capacity(conv.dispatch.pending_prompts.len());
        while let Some(prompt) = conv.dispatch.pending_prompts.pop_front() {
            if prompt.is_passive_background_completion() {
                prompts.push(prompt);
            } else {
                remaining.push_back(prompt);
            }
        }
        conv.dispatch.pending_prompts = remaining;
        prompts
    }

    pub(super) fn repair_restored_foreground_tool_calls(
        &mut self,
        session_id: &SessionId,
    ) -> usize {
        if session_id != &self.session_runtime.current_session_id {
            return 0;
        }
        let mut count = 0;
        for cid in self.restored_agent_ids(session_id) {
            let (calls, outer_turn): (Vec<ToolCallItem>, _) = self
                .agent_runtime
                .agent_registry
                .agents
                .get(&cid)
                .and_then(|conv| conv.identity.agent_id.as_deref())
                .and_then(|agent_id| self.session_runtime.agent_store.agent(agent_id))
                .map(|tree| {
                    (
                        tree.unresolved_foreground_tool_calls()
                            .into_iter()
                            .cloned()
                            .collect(),
                        tree.interrupted_tool_round_outer_turn(),
                    )
                })
                .unwrap_or_default();
            if let Some(outer_turn) = outer_turn
                && !calls.is_empty()
                && let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid)
                && matches!(agent.turn.turn_state, AgentTurnState::Idle)
            {
                // Canonical terminals may remain intercepted or admission-
                // blocked after startup. Restore their existing completion seam
                // rather than treating any later live Idle as recovery debt.
                agent.turn.outer_turn = path_crate_agent::OuterTurnRuntimeState::Active(outer_turn);
                agent.turn.turn_state = AgentTurnState::ToolsRunning {
                    remaining_calls: calls
                        .iter()
                        .map(|call| call.call_id.clone())
                        .collect::<Vec<_>>()
                        .into(),
                };
            }
            for call in calls {
                if self.is_pending_manual_compaction_call(&call.call_id) {
                    continue;
                }
                count += 1;
                self.tool_routing
                    .tool_runtime
                    .tool_agents
                    .insert(call.call_id.clone(), cid.clone());
                let display = (call.name.as_str() == "wait")
                    .then(|| {
                        self.normalized_input_wait_timeout_minutes(&call.arguments)
                            .ok()
                            .flatten()
                    })
                    .flatten()
                    .map(|minutes| tau_proto::ToolUseState {
                        args: format!("{minutes}m"),
                        status: tau_proto::ToolUseStatus::Error,
                        status_text: "interrupted".to_owned(),
                        ..Default::default()
                    });
                let error = ToolError {
                    captured_output: None,
                    presentation: Default::default(),
                    call_id: call.call_id.clone(),
                    tool_name: call.name,
                    tool_type: call.tool_type,
                    message: restored_tool_call_error_message(&call.call_id),
                    details: None,
                    originator: tau_proto::PromptOriginator::User,

                    display,
                };
                if let Some(call_ref) = self.persisted_tool_call_ref(&cid, &call.call_id) {
                    self.record_wait_tool_call_ref(&cid, call.call_id.clone(), call_ref);
                }
                self.publish_terminal_tool_error_with_cause(
                    Some(&cid),
                    Some(crate::harness::harness_connection_id()),
                    error,
                    tau_proto::ToolTerminalCause::RestartRepair,
                );
            }
        }
        count
    }

    pub(super) fn restored_background_tool_states_for_agent(
        &self,
        cid: &AgentId,
    ) -> Vec<tau_core::BackgroundToolCallState> {
        self.restored_agent_tool_history(cid)
            .map(|(tree, head, events)| tree.background_tool_calls_from(head, &events))
            .unwrap_or_default()
    }

    fn restored_agent_tool_history(
        &self,
        cid: &AgentId,
    ) -> Option<(
        &tau_core::AgentTree,
        Option<tau_core::NodeId>,
        Vec<tau_core::PersistedAgentEvent>,
    )> {
        let conv = self.agent_runtime.agent_registry.agents.get(cid)?;
        let agent_id = conv.identity.agent_id.as_deref()?;
        let Ok(events) = self.session_runtime.agent_store.agent_events(agent_id) else {
            tracing::warn!(target: "tau_harness", %agent_id, "failed to load restored agent events");
            return None;
        };
        let tree = self.session_runtime.agent_store.agent(agent_id)?;
        Some((tree, conv.identity.head, events))
    }

    pub(super) fn restored_agent_ids(&self, session_id: &SessionId) -> Vec<AgentId> {
        if session_id != &self.session_runtime.current_session_id {
            return Vec::new();
        }
        self.agent_runtime
            .agent_registry
            .agents
            .iter()
            .filter_map(|(cid, conv)| {
                (conv.identity.session_id == *session_id && conv.identity.agent_id.is_some())
                    .then_some(cid.clone())
            })
            .collect()
    }

    fn restore_background_tool_calls(&mut self, session_id: &SessionId) {
        self.prompt_coordination
            .pending_notices
            .restore_background_notices
            .retain(|(queued, _), _| queued != session_id);
        for cid in self.restored_agent_ids(session_id) {
            let Some((tree, head, events)) = self.restored_agent_tool_history(&cid) else {
                continue;
            };
            let states = tree.background_tool_calls_from(head, &events);
            let consumed =
                restored_wait_receipts::consumed_background_calls(tree, head, &events, &states);
            for state in states {
                let call = state.placeholder;
                let call_id = call.call_id.clone();
                if let Some(call_ref) = state.call_ref {
                    self.record_wait_tool_call_ref(&cid, call_id.clone(), call_ref);
                }
                match state.completion {
                    Some(tau_core::BackgroundToolCompletion::Result(result)) => {
                        self.record_wait_background_result(
                            &cid,
                            result,
                            state.terminal_observation,
                        );
                    }
                    Some(tau_core::BackgroundToolCompletion::Error(error)) => {
                        if error.restart_repair
                            || matches!(
                                state.terminal_cause,
                                Some(tau_proto::ToolTerminalCause::RestartRepair)
                            )
                        {
                            self.queue_background_repair_notice(&cid, &call_id);
                        }
                        let outcome = error.outcome;
                        self.record_wait_background_error(
                            &cid,
                            error,
                            state.terminal_observation,
                            outcome,
                        );
                    }
                    None => {
                        self.tool_routing
                            .tool_runtime
                            .tool_agents
                            .insert(call_id.clone(), cid.clone());
                        if !self.is_pending_manual_compaction_call(&call_id) {
                            self.publish_restored_background_repair(&cid, call);
                        }
                        continue;
                    }
                }
                self.remember_completed_tool_call(call_id.as_str(), Some(&cid));
                if consumed.contains(&call_id) {
                    self.consume_wait_background_completion(&cid, &call_id);
                }
            }
        }
    }

    fn publish_restored_background_repair(
        &mut self,
        cid: &AgentId,
        call: tau_core::BackgroundToolPlaceholder,
    ) {
        self.restore_wait_background_placeholder(cid, &call);
        let terminal = self.observe_tool_terminal(
            cid,
            &call.call_id,
            tau_proto::ToolTerminalCause::RestartRepair,
        );
        let error = ToolBackgroundError {
            restart_repair: true,
            outcome: Default::default(),
            captured_output: None,
            call_id: call.call_id.clone(),
            tool_name: call.tool_name,
            tool_type: call.tool_type,
            message: restored_background_tool_call_error_message(&call.call_id),
            details: None,
            originator: call.originator,

            display: None,
        };
        self.tool_routing
            .tool_runtime
            .pending_background_completions
            .insert(
                call.call_id.clone(),
                PendingBackgroundCompletion {
                    mode: BackgroundCompletionPromptMode::RestoreWaitOnly,
                    terminal,
                    terminal_kind: PendingBackgroundTerminalKind::Error(
                        BackgroundErrorOutcome::Error,
                    ),
                },
            );
        self.publish_for_agent_from(
            cid,
            Some(crate::harness::harness_connection_id()),
            Event::ToolBackgroundError(error),
        );
    }

    pub(super) fn repair_restored_session_tool_state(&mut self, session_id: &SessionId) {
        self.restore_tool_output_residencies(session_id);
        self.repair_restored_foreground_tool_calls(session_id);
        self.restore_background_tool_calls(session_id);
        let ready_requests: Vec<_> = self
            .prompt_coordination
            .compaction_runtime
            .accepted_manual_tools
            .iter()
            .filter_map(|(request_id, accepted)| {
                (accepted
                    .request
                    .tool_source()
                    .is_some_and(|source| source.resume_inference)
                    && self.manual_request_has_complete_tool_round(request_id))
                .then(|| {
                    self.runtime_agent_id_for_target_agent(Some(
                        accepted.request.target_agent_id.as_str(),
                    ))
                    .map(|target_cid| (target_cid, request_id.clone()))
                })
                .flatten()
            })
            .collect();
        for (target_cid, request_id) in ready_requests {
            self.start_accepted_manual_compaction(&target_cid, &request_id);
        }
    }

    /// Publish a single ordered timer mutation for this process's binding.
    pub(super) fn publish_pending_timer_presets(&mut self, agent_id: &tau_proto::AgentId) {
        let Some(started_at) = self.session_runtime.binding_started_at else {
            return;
        };
        if self.session_runtime.pending_timer_presets.is_empty()
            || self.session_runtime.publishing_timer_presets
        {
            return;
        }
        let timers = self.session_runtime.pending_timer_presets.clone();
        self.session_runtime.publishing_timer_presets = true;
        self.session_runtime.retry_timer_presets = false;
        self.publish_event(
            None,
            Event::AgentTimerPresetsApplied(tau_proto::timer_preset::AgentTimerPresetsApplied {
                session_id: self.session_runtime.current_session_id.clone(),
                agent_id: agent_id.clone(),
                started_at,
                previous_end: self
                    .session_runtime
                    .store
                    .previous_timer_stop(&self.session_runtime.current_session_id),
                timers,
            }),
        );
    }

    pub(crate) fn start_session_init(
        &mut self,
        session_id: SessionId,
        reason: tau_proto::SessionStartReason,
    ) {
        if self.session_runtime.binding_started_at.is_none() {
            self.session_runtime.binding_started_at = Some(tau_proto::UnixMicros::now());
            self.session_runtime.pending_timer_presets = self
                .config
                .accepted_harness_settings
                .timers
                .iter()
                .filter(|(_, timer)| match reason {
                    tau_proto::SessionStartReason::Initial => timer.on_start,
                    tau_proto::SessionStartReason::Resume => timer.on_resume,
                })
                .map(|(id, timer)| (id.clone(), timer.clone()))
                .collect();
        }
        if matches!(reason, tau_proto::SessionStartReason::Resume) {
            self.queue_restore_notice_for_resumed_session(&session_id);
        }
        let waiting_on = self.session_init_provider_ids();
        self.publish_event(
            None,
            Event::SessionStarted(tau_proto::SessionStarted {
                session_id: session_id.clone(),
                reason,
            }),
        );
        if waiting_on.is_empty() {
            if let Err(error) = self.complete_session_init(session_id, reason) {
                self.emit_harness_failure(&format!("failed to initialize session: {error}"));
                self.session_runtime.turn_state = TurnState::Idle;
            }
            return;
        }

        self.session_runtime.turn_state = TurnState::InitializingSession {
            session_id,
            reason,
            waiting_on,
        };
    }

    pub(super) fn handle_extension_context_ready(
        &mut self,
        source_id: &tau_proto::ConnectionId,
        ready: tau_proto::ExtensionContextReady,
    ) -> Result<(), HarnessError> {
        if ready.session_id != self.session_runtime.current_session_id {
            return Ok(());
        }
        let source_id = source_id.clone();
        let should_finalize = self
            .prompt_coordination
            .context_discovery
            .pending_agents
            .get_mut(&ready.agent_id)
            .filter(|pending| pending.initialization_id == ready.agent_initialization_id)
            .is_some_and(|pending| {
                if pending
                    .workdir_sources
                    .get(&source_id)
                    .is_some_and(|source| source.deadline.is_some())
                {
                    return false;
                }
                pending.waiting_on.remove(&source_id) && pending.waiting_on.is_empty()
            });
        if should_finalize && let Err(error) = self.finalize_agent_discovery(&ready.agent_id) {
            self.fail_agent_initialization(&ready.agent_id, &error.to_string());
        }
        Ok(())
    }

    pub(super) fn handle_extension_session_context_ready(
        &mut self,
        source_id: &tau_proto::ConnectionId,
        ready: tau_proto::ExtensionSessionContextReady,
    ) -> Result<(), HarnessError> {
        if ready.session_id != self.session_runtime.current_session_id {
            return Ok(());
        }
        let source_id = source_id.clone();
        let completed_session = match &mut self.session_runtime.turn_state {
            TurnState::InitializingSession {
                session_id,
                reason,
                waiting_on,
            } => {
                let removed = waiting_on.remove(&source_id);
                if removed && waiting_on.is_empty() {
                    Some((session_id.clone(), *reason))
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some((session_id, reason)) = completed_session {
            self.complete_session_init(session_id, reason)?;
        }
        Ok(())
    }

    pub(super) fn maybe_complete_session_init_for_disconnect(
        &mut self,
        connection_id: &tau_proto::ConnectionId,
    ) {
        let completed_session = match &mut self.session_runtime.turn_state {
            TurnState::InitializingSession {
                session_id,
                reason,
                waiting_on,
            } => {
                let removed = waiting_on.remove(connection_id);
                if removed && waiting_on.is_empty() {
                    Some((session_id.clone(), *reason))
                } else {
                    None
                }
            }
            _ => None,
        };

        if let Some((session_id, reason)) = completed_session
            && let Err(error) = self.complete_session_init(session_id, reason)
        {
            self.emit_harness_failure(&format!("failed to initialize session: {error}"));
            self.session_runtime.turn_state = TurnState::Idle;
        }
    }

    pub(super) fn required_skill_unavailable_reason(
        &mut self,
        skill_name: &tau_proto::SkillName,
        role_name: &str,
    ) -> Option<String> {
        if let Some(message) = tau_skills::skill_name_validation_message(skill_name.as_str()) {
            return Some(format!("`{skill_name}` has invalid skill name: {message}"));
        }
        let Some(skill) = self
            .prompt_coordination
            .context_discovery
            .skills
            .get(skill_name)
        else {
            return Some(format!("`{skill_name}` is not discovered"));
        };
        if !skill
            .visibility
            .allows(role_name, &self.role_group_name_for_role(role_name))
        {
            return Some(format!("`{skill_name}` is excluded for role `{role_name}`"));
        }
        if skill.disable_model_invocation {
            return Some(format!(
                "`{skill_name}` is hidden from model-side skill loading"
            ));
        }
        let source = skill.source.clone();
        match source.sample() {
            Ok((_, warning)) => {
                if let Some(warning) = warning {
                    self.emit_context_frontmatter_warning(Path::new(&source.label()), &warning);
                }
            }
            Err(error) => {
                return Some(format!(
                    "`{skill_name}` could not be loaded from {}: {error}",
                    source.label()
                ));
            }
        }
        None
    }

    pub(super) fn unavailable_required_skills(
        &mut self,
        role_name: &str,
        role: &tau_config::settings::AgentRole,
    ) -> Vec<String> {
        role.required_skills
            .iter()
            .filter_map(|skill| self.required_skill_unavailable_reason(skill, role_name))
            .collect()
    }

    pub(super) fn format_required_skill_role_notice(role_name: &str, reasons: &[String]) -> String {
        let reason_text = reasons.join("; ");
        format!(
            "role `{role_name}` disabled: required skill(s) unavailable: {reason_text}; \
             install/fix the required skill(s) or remove them from `required_skills`"
        )
    }

    pub(super) fn enforce_required_role_skills(&mut self) -> Result<(), HarnessError> {
        for skill in tau_skills::built_in_skills() {
            for diagnostic in skill.diagnostics {
                if diagnostic.kind == tau_skills::DiagnosticKind::Frontmatter {
                    self.emit_context_frontmatter_warning(&diagnostic.path, &diagnostic.message);
                }
            }
        }
        let roles = self.config.available_roles.clone();
        let disabled = roles
            .iter()
            .filter_map(|(role_name, role)| {
                let reasons = self.unavailable_required_skills(role_name, role);
                (!reasons.is_empty()).then(|| {
                    (
                        role_name.clone(),
                        Self::format_required_skill_role_notice(role_name, &reasons),
                    )
                })
            })
            .collect::<Vec<_>>();
        if disabled.is_empty() {
            return Ok(());
        }

        // A conversational UI has requested main before session readiness. Its
        // implicit ordinary composer role is unused; validate main through the
        // normal creation path instead. Explicit roles and headless startup
        // still require their selected ordinary role.
        let unused_ordinary_fallback = self.startup_ordinary_role_is_unused();
        let selected_role = self.config.selected_role.clone();
        let mut selected_role_error = None;
        for (role_name, message) in disabled {
            self.config.available_roles.remove(&role_name);
            self.config.role_overrides.remove(&role_name);
            self.config.disabled_role_reasons.insert(
                role_name.clone(),
                DisabledRoleReason {
                    message: message.clone(),
                },
            );
            self.emit_notice(
                tau_proto::notice_kind::HARNESS_CONFIG_ERROR,
                tau_proto::NoticeLevel::Warning,
                tau_proto::NoticePurpose::Alert,
                &message,
            );
            if role_name == selected_role && !unused_ordinary_fallback {
                selected_role_error = Some(message);
            }
        }
        self.publish_event(
            None,
            Event::HarnessRolesAvailable(tau_proto::HarnessRolesAvailable {
                roles: role_infos(
                    &self.config.accepted_harness_settings.provider_aliases,
                    &self.provider_runtime.model_info,
                    &self.config.available_roles,
                    &self.provider_runtime.available_models,
                ),
                groups: self.current_role_groups(),
                custom_prompts: self.config.custom_prompts.clone(),
            }),
        );
        self.publish_delegate_roles_context();
        if let Some(message) = selected_role_error {
            return Err(HarnessError::Participant(format!(
                "{message}; selected/default role is unavailable"
            )));
        }
        if self.config.available_roles.is_empty() {
            return Err(HarnessError::Participant(
                "no roles remain enabled after required skill validation".to_owned(),
            ));
        }
        Ok(())
    }

    pub(super) fn complete_session_init(
        &mut self,
        session_id: SessionId,
        reason: tau_proto::SessionStartReason,
    ) -> Result<(), HarnessError> {
        // Synchronous per-agent finalization below can reenter dispatch. Keep
        // the global barrier held until all session repair and setup is done,
        // including the no-provider fast path which started from Idle.
        self.session_runtime.turn_state = TurnState::InitializingSession {
            session_id: session_id.clone(),
            reason,
            waiting_on: HashSet::new(),
        };
        // AGENTS.md and skill context is agent-scoped. Session init only waits
        // for discovery; the discovered context is injected when a durable
        // agent is explicitly created from the UI's current role/cwd
        // state.
        // Restored agents own independent remembered projects. The startup-cwd
        // session inventory cannot decide their required-skill availability or
        // remove the role definitions needed for per-agent recovery
        // diagnostics. Fresh initialization remains strict in
        // finalize_agent_discovery.
        if !matches!(reason, tau_proto::SessionStartReason::Resume) {
            self.enforce_required_role_skills()?;
        }
        self.publish_session_skills_projection();
        // A resumed roster is already live before session discovery completes.
        // Start one fresh correlated initialization for every restored member
        // before any replay activation or queued prompt can dispatch.
        let restored = self
            .agent_runtime
            .agent_registry
            .agents
            .iter()
            .filter_map(|(cid, agent)| {
                agent
                    .identity
                    .agent_id
                    .clone()
                    .map(|agent_id| (cid.clone(), agent_id))
            })
            .collect::<Vec<_>>();
        for (cid, agent_id) in restored {
            self.ensure_loaded_agent_for_agent(&cid, &agent_id);
        }
        self.prompt_coordination
            .context_discovery
            .initialized_sessions
            .insert(session_id.clone());
        // Catch up before repair: repair appends its synthetic tool errors to
        // the durable log as it publishes them live, so running it first
        // would deliver each error twice (live, then replay-marked) to peers
        // subscribed before init.
        self.catch_up_subscribers_after_session_init();
        if matches!(reason, tau_proto::SessionStartReason::Resume) {
            self.repair_restored_session_tool_state(&session_id);
            self.consume_restored_self_compaction_deliveries();
        }
        self.reconcile_pending_context_recoveries(true);
        self.resume_restored_compaction_checkpoints(RestoredCheckpointAuthority::DiscoveryComplete);
        self.request_prompt_prewarm(&session_id);
        self.session_runtime.turn_state = TurnState::Idle;
        self.drain_publish_idle_dispatches();
        self.try_publish_ready_uncertain_supersessions();
        self.try_advance_queue();
        self.finish_history_startup();
        self.runtime_io.delegates.startup_complete();
        Ok(())
    }

    pub(super) fn request_prompt_prewarm(&mut self, session_id: &SessionId) {
        tracing::debug!(
            target: "harness",
            session_id = %session_id,
            "skipping prompt prewarm: no agent has been created yet",
        );
    }

    pub(super) fn finalize_agent_discovery(
        &mut self,
        agent_id: &tau_proto::AgentId,
    ) -> Result<(), HarnessError> {
        if self.history_load_is_pending(agent_id) {
            return Ok(());
        }
        let role = self
            .runtime_agent_id_for_target_agent(Some(agent_id.as_str()))
            .and_then(|cid| self.agent_runtime.agent_registry.agents.get(&cid))
            .map(|agent| self.role_name_for_agent(agent).to_owned())
            .unwrap_or_else(|| self.config.selected_role.clone());
        let group = self.role_group_name_for_role(&role);
        let required_skills = self
            .config
            .available_roles
            .get(&role)
            .map(|role| role.required_skills.clone())
            .unwrap_or_default();
        let established = self
            .prompt_coordination
            .context_discovery
            .frozen_agents
            .contains_key(agent_id)
            || self
                .session_runtime
                .agent_store
                .agent(agent_id.as_str())
                .is_some_and(|tree| tree.initialization_context().is_some());
        if self
            .runtime_agent_id_for_target_agent(Some(agent_id.as_str()))
            .is_none()
        {
            self.prompt_coordination
                .context_discovery
                .pending_agents
                .remove(agent_id);
            return Ok(());
        }
        let Some(pending) = self
            .prompt_coordination
            .context_discovery
            .pending_agents
            .get_mut(agent_id)
        else {
            return Ok(());
        };
        if !pending.waiting_on.is_empty() || pending.publishing_revision == Some(pending.revision) {
            return Ok(());
        }
        let mut diagnostics = Vec::new();
        let mut frontmatter_warnings = Vec::new();
        let mut candidates = pending.skill_candidates.clone();
        let names = candidates.keys().cloned().collect::<Vec<_>>();
        for name in names {
            loop {
                let Some(winner) = candidates
                    .get(&name)
                    .and_then(|slots| selected_skill_candidate(slots))
                    .cloned()
                else {
                    pending.skills.remove(&name);
                    break;
                };
                if let Ok((_, warning)) = winner.source.sample() {
                    if let Some(warning) = warning {
                        frontmatter_warnings.push((winner.source.label(), warning));
                    }
                    pending.skills.insert(name.clone(), winner);
                    break;
                }
                diagnostics.push(format!(
                    "skill skipped at agent initialization: {} from {} is unreadable",
                    name,
                    winner.source.label()
                ));
                if let Some(slots) = candidates.get_mut(&name) {
                    if let Some(i) = slots.iter().position(|candidate| {
                        candidate.source_id == winner.source_id
                            && candidate.source.label() == winner.source.label()
                    }) {
                        slots.remove(i);
                    }
                    if slots.is_empty() {
                        candidates.remove(&name);
                    }
                }
            }
        }
        // Resolve loadability and collisions without role policy first. A
        // hidden winner must never reveal a lower-priority duplicate.
        pending
            .skills
            .retain(|_, skill| skill.visibility.allows(&role, &group));
        // Overlapping sources may capture the same canonical file at different
        // times. Expose the first eligible source slot, never competing
        // versions.
        let mut visible_paths = HashSet::new();
        let metadata = self
            .session_runtime
            .agent_store
            .agent(agent_id)
            .map(|tree| tree.metadata());
        let workdirs = pending
            .workdir_sources
            .values()
            .filter(|s| s.error.is_none())
            .filter_map(|s| match &metadata?.get(&s.metadata_key)?.value {
                tau_proto::CborValue::Text(path)
                    if !Path::new(path)
                        .components()
                        .any(|c| c == Component::ParentDir) =>
                {
                    Some(Path::new(path))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        // Reserve scoped user identities even when ineligible: a distinct
        // project observation of the same path must not reveal its location.
        let scoped_paths = pending
            .agents_files
            .iter()
            .filter(|file| file.applies_to.is_some())
            .map(|file| file.file_path.as_path())
            .collect::<HashSet<_>>();
        let filtered_agents_files = pending
            .agents_files
            .iter()
            .filter(|file| {
                tau_skills::parse_context_frontmatter(&file.content)
                    .visibility
                    .allows(&role, &group)
            })
            .filter(|file| {
                file.applies_to
                    .as_ref()
                    .is_none_or(|dir| workdirs.iter().any(|cwd| cwd.starts_with(dir)))
            })
            .filter(|file| {
                file.applies_to.is_some() || !scoped_paths.contains(file.file_path.as_path())
            })
            .filter(|file| visible_paths.insert(file.file_path.as_path()))
            .cloned()
            .collect::<Vec<_>>();
        let mut discovery_diagnostics = pending
            .workdir_sources
            .values()
            .filter_map(|source| source.error.clone())
            .collect::<Vec<_>>();
        let unavailable = required_skills
            .iter()
            .filter(|name| {
                pending
                    .skills
                    .get(*name)
                    .is_none_or(|skill| skill.disable_model_invocation)
            })
            .map(|name| format!("`{name}` is unavailable in the finalized context"))
            .collect::<Vec<_>>();
        if !unavailable.is_empty() && !established {
            let message = format!(
                "agent `{agent_id}` initialization failed: required skill(s) unavailable for role `{role}`: {}",
                unavailable.join("; "),
            );
            for (source, warning) in frontmatter_warnings {
                self.emit_context_frontmatter_warning(Path::new(&source), &warning);
            }
            self.emit_notice(
                tau_proto::notice_kind::HARNESS_CONFIG_ERROR,
                tau_proto::NoticeLevel::Warning,
                tau_proto::NoticePurpose::Alert,
                &message,
            );
            return Err(HarnessError::Participant(message));
        }
        if !unavailable.is_empty() {
            let missing = format!(
                "Required skills unavailable for role `{role}`: {}. The agent remains loaded; restore the skill in its owning source. Normal activity refreshes user and project skills; a workdir setter refreshes its project immediately.",
                unavailable.join("; "),
            );
            for source in pending.workdir_sources.values_mut() {
                if let Some(refresh) = &mut source.refresh {
                    refresh.error.get_or_insert_with(|| missing.clone());
                }
            }
            discovery_diagnostics.push(missing);
        }
        discovery_diagnostics.sort();
        discovery_diagnostics.dedup();
        let mut discovery_refreshes = pending.superseded_refreshes.clone();
        discovery_refreshes.extend(
            pending
                .workdir_sources
                .values()
                .filter_map(|source| source.refresh.clone()),
        );
        discovery_refreshes.sort_by(|a, b| {
            a.metadata_key
                .cmp(&b.metadata_key)
                .then(a.refresh_id.cmp(&b.refresh_id))
        });
        let initialization_id = pending.initialization_id.clone();
        let agents_files = filtered_agents_files
            .iter()
            .map(|file| tau_proto::DiscoveryAgentsFileSummary {
                display_path: file.display_path.clone(),
                file_path: file.file_path.clone(),
                lines: file.content.lines().count() as u64,
                bytes: file.content.len() as u64,
            })
            .collect();
        let mut discovery_items = crate::prompt::discovery_context_items(
            &effective_skills(&pending.skills),
            &filtered_agents_files,
        );
        for item in &mut discovery_items {
            if let Some(name) = item.identity.strip_prefix("skill:")
                && let Some(skill) = pending.skills.get(name)
                && let path = skill.source.label()
                && let Ok((body, _)) = skill.source.sample()
            {
                let owner = match &skill.source {
                    DiscoveredSkillSource::Catalog { owner_name, .. } => owner_name.as_ref(),
                    DiscoveredSkillSource::BuiltIn { .. } => None,
                };
                let data = if let Some(owner) = owner {
                    serde_json::to_vec(&(&item.version, owner, path, body.to_hex().as_str()))
                } else {
                    serde_json::to_vec(&(&item.version, path, body.to_hex().as_str()))
                }
                .expect("discovery version serializes");
                item.version = blake3::hash(&data).to_hex().to_string();
            }
        }
        let context = tau_proto::AgentInitializationContextSet {
            discovery_items,
            discovery_revision: pending.revision,
            discovery_refreshes,
            discovery_diagnostics,
            session_id: self.session_runtime.current_session_id.clone(),
            agent_id: agent_id.clone(),
            agent_initialization_id: initialization_id,
            agents_message: None,
            effective_skills: effective_skills(&pending.skills),
            agents_files,
        };
        pending.publishing_revision = Some(pending.revision);
        // Only a soft refresh can settle without a durable replacement.
        // Still install new hidden candidates and source-owned fallback inputs.
        let unchanged = pending.superseded_refreshes.is_empty()
            && (!context.discovery_refreshes.is_empty()
                || pending.user_refresh_revision == Some(pending.revision))
            && pending
                .workdir_sources
                .values()
                .all(|s| s.refresh.is_none() || s.full_refresh)
            && self
                .session_runtime
                .agent_store
                .agent(agent_id)
                .and_then(|tree| tree.initialization_context())
                .is_some_and(|old| {
                    old.agent_initialization_id == context.agent_initialization_id
                        && old.effective_skills == context.effective_skills
                        && old.agents_files == context.agents_files
                        && old.discovery_items == context.discovery_items
                        && old.discovery_diagnostics == context.discovery_diagnostics
                });
        for diagnostic in diagnostics {
            self.emit_info_important(&diagnostic);
        }
        for (source, warning) in frontmatter_warnings {
            self.emit_context_frontmatter_warning(Path::new(&source), &warning);
        }
        if unchanged {
            self.apply_finalized_agent_initialization_context(&context);
            return Ok(());
        }
        let event = Event::AgentInitializationContextSet(context);
        let cid = self
            .runtime_agent_id_for_target_agent(Some(agent_id.as_str()))
            .expect("agent route checked before discovery finalization");
        self.publish_event_for_agent(&cid, None, event);
        Ok(())
    }

    /// Terminate only the rejected initialization's existing request/runtime
    /// owner. A malformed or unavailable required skill must not kill the
    /// harness or leave a permanently waiting agent.
    pub(super) fn fail_agent_initialization(
        &mut self,
        agent_id: &tau_proto::AgentId,
        message: &str,
    ) {
        if self.main_agent_id() == Some(agent_id) {
            self.emit_info_important(&format!(
                "session main agent `{agent_id}` is unavailable: {message}"
            ));
        }
        let Some(cid) = self.runtime_agent_id_for_target_agent(Some(agent_id.as_str())) else {
            return;
        };
        if let Some(start_id) = self
            .agent_runtime
            .agent_registry
            .start_coordinator
            .agents
            .get(&cid)
            .copied()
        {
            self.begin_start_failure(start_id, tau_proto::AgentStartFailure::DispatchRejected);
            return;
        }
        self.fail_rendered_previews_for_agent(agent_id, message);
        self.fail_pending_initial_prompts(
            &cid,
            tau_proto::AgentPromptFailureStage::Preprocessing,
            message,
        );
        if !self.fail_operator_load(agent_id, &cid, message) {
            self.remove_agent_expected(&cid);
        }
    }

    pub(super) fn apply_finalized_agent_initialization_context(
        &mut self,
        context: &tau_proto::AgentInitializationContextSet,
    ) {
        self.begin_history_preparation(&context.agent_id);
        self.apply_finalized_agent_context_with_history_pinned(context);
        self.finish_history_preparation(&context.agent_id);
    }

    /// Keeps discovery's final synchronous consumers pinned after removing its
    /// pending entry and through nested publication and resumed dispatch.
    fn apply_finalized_agent_context_with_history_pinned(
        &mut self,
        context: &tau_proto::AgentInitializationContextSet,
    ) {
        let current = self
            .prompt_coordination
            .context_discovery
            .pending_agents
            .get(&context.agent_id)
            .is_some_and(|pending| {
                pending.initialization_id == context.agent_initialization_id
                    && pending.revision == context.discovery_revision
            });
        if !current {
            return;
        }
        let pending = self
            .prompt_coordination
            .context_discovery
            .pending_agents
            .remove(&context.agent_id)
            .expect("checked current pending revision");
        for (source, catalog) in &pending.catalog_ids {
            let _ = self.runtime_io.bus.send_to(
                source,
                None,
                HarnessOutputMessage::SkillCatalogAccepted(*catalog),
            );
        }
        let projection = tau_proto::HarnessAgentContextInitialized {
            discovery_revision: context.discovery_revision,
            discovery_refreshes: context.discovery_refreshes.clone(),
            discovery_diagnostics: context.discovery_diagnostics.clone(),
            session_id: context.session_id.clone(),
            agent_id: context.agent_id.clone(),
            agent_initialization_id: pending.initialization_id.clone(),
            effective_skills: effective_skills(&pending.skills),
            listed_skills: effective_skills(&pending.skills)
                .into_iter()
                .filter(|skill| skill.add_to_prompt && !skill.disable_model_invocation)
                .collect(),
            agents_files: context.agents_files.clone(),
        };
        self.prompt_coordination
            .context_discovery
            .frozen_agents
            .insert(context.agent_id.clone(), pending);
        self.prompt_coordination
            .context_discovery
            .initialized_agent_context
            .insert(context.agent_id.clone(), projection.clone());
        self.publish_event(
            Some(crate::harness::harness_connection_id()),
            Event::HarnessAgentContextInitialized(projection),
        );
        self.complete_rendered_previews(&context.agent_id);
        if let Some(cid) = self.runtime_agent_id_for_target_agent(Some(context.agent_id.as_str())) {
            self.resume_discovery_fold(&cid);
        }
        self.resume_discovery_dispatches(&context.agent_id);
        self.drain_publish_idle_dispatches();
        self.try_advance_queue();
        self.finish_history_discovery(context);
        self.complete_operator_load(context);
    }

    /// Rebuild payload-free activation obligations from uncovered durable
    /// facts.
    pub(super) fn derive_replay_message_wakes(
        &self,
        agent_id: &str,
    ) -> VecDeque<PendingMessageWake> {
        let Some(tree) = self.session_runtime.agent_store.agent(agent_id) else {
            return VecDeque::new();
        };
        let Ok(records) = self.session_runtime.agent_store.agent_events(agent_id) else {
            return VecDeque::new();
        };
        records
            .iter()
            .filter_map(|record| {
                let source = match &record.event {
                    Event::ToolOutputUpdated(update)
                        if !tree.tool_output_is_native(update.call) =>
                    {
                        Some(PendingMessageWakeSource::ToolOutput {
                            call: update.call,
                            call_id: update.output.call_id.clone(),
                            durable_event_seq: record.seq,
                            terminal: false,
                        })
                    }
                    // Final output is context, not a new activation authority.
                    // Existing native continuation, correlated completion
                    // notices and dedicated compaction delivery retain their
                    // active/passive/retry rules across restart.
                    // Retained main reviews remain explicit approval sources;
                    // restart must not rerun a review decision automatically.
                    Event::AgentMessageReceived(message)
                        if matches!(
                            message.peer_review,
                            Some(
                                tau_proto::PeerMessageReview::Pending { .. }
                                    | tau_proto::PeerMessageReview::Outbound { .. }
                            )
                        ) =>
                    {
                        None
                    }
                    Event::AgentMessageReceived(message) => {
                        Some(PendingMessageWakeSource::AgentMessageReceived {
                            live_receipt: false,
                            durable_event_seq: record.seq,
                            activation_class: agent_message_activation_class(message)?,
                            peer_admission_bytes: None,
                        })
                    }
                    Event::AgentPassiveContextAppended(output) if output.inference_activation => {
                        Some(PendingMessageWakeSource::ExtensionOutput {
                            durable_event_seq: record.seq,
                        })
                    }
                    event if event.message_agent_target().is_some() => {
                        tau_proto::project_message_fact(event)
                            .and_then(Result::ok)
                            .filter(|projection| projection.activates_model)
                            .map(|_| PendingMessageWakeSource::MessageFact {
                                durable_event_seq: record.seq,
                                identity: PendingMessageIdentity::from_event(event),
                            })
                    }
                    _ => None,
                }?;
                let node_id = tree.node_for_durable_event_seq(record.seq);
                let covered = node_id.is_some_and(|node_id| {
                    records
                        .iter()
                        .skip(record.seq.get() as usize + 1)
                        .any(|later| {
                            matches!(
                                &later.event,
                                Event::AgentInferenceDispatchStarted(checkpoint)
                                    if tree.is_ancestor_head(
                                        tau_proto::AgentHead::Node(node_id),
                                        checkpoint.through,
                                    )
                            )
                        })
                });
                if covered {
                    return None;
                }
                Some(crate::agent::PendingMessageWake {
                    ui_context_item: tau_proto::QueuedContextItem::from_event(&record.event),
                    source,
                    node_id,
                    activation_observation: None,
                    source_observation: Some(record.observation_id),
                    delivery_schedule: Some(
                        if record.event.delivery_delay() == Some(Duration::MAX) {
                            DeliverySchedule::passive(Instant::now())
                        } else {
                            DeliverySchedule::replay_ready(Instant::now())
                        },
                    ),
                })
            })
            .collect()
    }

    /// Rebuild each uncovered activating prompt occurrence by durable sequence.
    pub(super) fn derive_replay_prompt_activations(
        &self,
        agent_id: &str,
    ) -> Vec<ReplayPromptActivationOccurrence> {
        let Some(tree) = self.session_runtime.agent_store.agent(agent_id) else {
            return Vec::new();
        };
        let Ok(records) = self.session_runtime.agent_store.agent_events(agent_id) else {
            return Vec::new();
        };
        records
            .iter()
            .filter(|record| {
                matches!(
                    &record.event,
                    Event::AgentPromptSubmitted(prompt) if prompt.inference_activation
                ) || matches!(
                    &record.event,
                    Event::AgentUserMessageInjected(prompt) if prompt.inference_activation
                ) || matches!(
                    &record.event,
                    Event::AgentPromptSteered(prompt) if prompt.inference_activation
                )
            })
            .filter_map(|record| {
                let node_id = tree.node_for_durable_event_seq(record.seq);
                let covered = node_id.is_some_and(|node_id| {
                    records
                        .iter()
                        .skip(record.seq.get() as usize + 1)
                        .any(|later| {
                            matches!(
                                &later.event,
                                Event::AgentInferenceDispatchStarted(checkpoint)
                                    if tree.is_ancestor_head(
                                        tau_proto::AgentHead::Node(node_id),
                                        checkpoint.through,
                                    )
                            )
                        })
                });
                (!covered).then_some(ReplayPromptActivationOccurrence {
                    source_seq: record.seq,
                    placement: node_id.map_or(
                        ReplayPromptActivationPlacement::Deferred,
                        ReplayPromptActivationPlacement::Materialized,
                    ),
                })
            })
            .collect()
    }

    /// Identify opt-in startup prerequisites without restoring runtime agents
    /// or publishing recovery facts. Rehydration can repair canonical journals,
    /// so sessions with these roles must wait for effective tool availability.
    /// Unused roles do not alter ordinary resume ordering.
    pub(super) fn required_tool_roles_before_restore(
        &mut self,
    ) -> Result<Vec<String>, HarnessError> {
        if !self
            .config
            .available_roles
            .values()
            .any(|role| !role.required_tools.is_empty())
        {
            return Ok(Vec::new());
        }
        let has_requirements = |role_name: &str| {
            self.config
                .available_roles
                .get(role_name)
                .is_some_and(|role| !role.required_tools.is_empty())
        };
        let mut roles = Vec::new();
        if has_requirements(&self.config.selected_role) {
            roles.push(self.config.selected_role.clone());
        }
        let loaded = self
            .session_runtime
            .store
            .load_session(self.session_runtime.current_session_id.as_str())?
            .map(|membership| {
                membership
                    .loaded_agents()
                    .into_iter()
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        for agent_id in loaded {
            let restored = self.restored_agent_runtime_from_log(agent_id.as_str());
            let role = restored
                .role
                .unwrap_or_else(|| self.config.selected_role.clone());
            if restored.resumable && has_requirements(&role) && !roles.contains(&role) {
                roles.push(role);
            }
        }
        Ok(roles)
    }

    pub(super) fn rehydrate_agents_from_session(&mut self) -> Result<(), HarnessError> {
        if let Err(error) = self
            .session_runtime
            .store
            .lock_and_load_session(self.session_runtime.current_session_id.as_str())
        {
            self.agent_runtime.agent_registry.roster_valid = false;
            self.emit_harness_failure(&format!(
                "failed to recover session membership during restore: {error}"
            ));
            return Ok(());
        }
        if let Err(error) = self
            .session_runtime
            .store
            .lock_and_recover_session_restore_events(
                self.session_runtime.current_session_id.as_str(),
            )
        {
            self.emit_harness_failure(&format!(
                "failed to recover session restore facts during restore: {error}"
            ));
            return Ok(());
        }
        let history = self
            .session_runtime
            .store
            .session_events(self.session_runtime.current_session_id.as_str());
        let ephemeral_history = self
            .session_runtime
            .store
            .ephemeral_membership_events(self.session_runtime.current_session_id.as_str());
        let membership = self
            .session_runtime
            .store
            .load_session(self.session_runtime.current_session_id.as_str())
            .map(|membership| membership.cloned());
        let (events, ephemeral_events, membership) = match (history, ephemeral_history, membership)
        {
            (Ok(events), Ok(ephemeral_events), Ok(Some(membership))) => {
                (events, ephemeral_events, membership)
            }
            (Ok(events), Ok(ephemeral_events), Ok(None))
                if events.is_empty() && ephemeral_events.is_empty() =>
            {
                self.finish_native_restore();
                return Ok(());
            }
            (history, ephemeral_history, membership) => {
                self.agent_runtime.agent_registry.roster_valid = false;
                self.emit_harness_failure(&format!(
                    "failed to load session membership during restore: history={:?}, ephemeral={:?}, current={:?}",
                    history.err(),
                    ephemeral_history.err(),
                    membership.err()
                ));
                return Ok(());
            }
        };
        let durable_ever_loaded = events
            .iter()
            .filter_map(|entry| match &entry.event {
                Event::SessionAgentLoaded(loaded) if !loaded.ephemeral => {
                    Some(loaded.agent_id.clone())
                }
                _ => None,
            })
            .collect::<HashSet<_>>();
        let ever_loaded = events
            .iter()
            .chain(&ephemeral_events)
            .filter_map(|entry| match &entry.event {
                Event::SessionAgentLoaded(loaded) => Some(loaded.agent_id.clone()),
                _ => None,
            })
            .collect::<HashSet<_>>();
        let loaded_agents = membership
            .loaded_agents()
            .into_iter()
            .cloned()
            .collect::<Vec<_>>();
        self.agent_runtime
            .agent_registry
            .session_ever_loaded
            .extend(ever_loaded.iter().cloned());
        self.agent_runtime.agent_registry.roster_ever_loaded = ever_loaded;
        self.agent_runtime.agent_registry.roster_durable_ever_loaded = durable_ever_loaded;
        self.agent_runtime.agent_registry.roster_loaded = loaded_agents.iter().cloned().collect();
        let mut restored_parent_edges = Vec::new();
        let mut restored_output_length_steers = Vec::new();
        let mut restored_output_length_dormant = Vec::new();
        for agent_id in loaded_agents {
            match self
                .session_runtime
                .agent_store
                .lock_and_recover_agent(agent_id.as_str())
            {
                Ok(Some(_)) => {}
                Ok(None) => {
                    self.emit_harness_failure(&format!(
                        "failed to load restored agent `{agent_id}`: journal is missing"
                    ));
                    continue;
                }
                Err(
                    error @ tau_core::AgentStoreError::Persistence(
                        tau_core::PersistenceAdmissionError::PermissionDenied(_),
                    ),
                ) => return Err(error.into()),
                Err(error) => {
                    self.emit_harness_failure(&format!(
                        "failed to load restored agent `{agent_id}`: {error}"
                    ));
                    continue;
                }
            }
            if !self
                .session_runtime
                .agent_store
                .agent_has_committed_identity(&agent_id)
            {
                self.emit_harness_failure(&format!(
                    "failed to load restored agent `{agent_id}`: journal has no committed creation"
                ));
                continue;
            }
            let head = self
                .session_runtime
                .agent_store
                .agent(agent_id.as_str())
                .and_then(|tree| tree.head());
            let cid = agent_id.clone();
            self.seed_agent_creator_topology(&agent_id);
            let display_name = self
                .session_runtime
                .agent_store
                .agent(agent_id.as_str())
                .and_then(|tree| tree.display_name().map(str::to_owned));
            let restored_runtime = self.restored_agent_runtime_from_log(agent_id.as_str());
            if !restored_runtime.resumable {
                self.agent_runtime
                    .agent_registry
                    .restored_unavailable
                    .insert(
                        agent_id.clone(),
                        restored_runtime
                            .role
                            .unwrap_or_else(|| self.config.selected_role.clone()),
                    );
                continue;
            }
            let builtin_query_id = match &restored_runtime.originator {
                tau_proto::PromptOriginator::Extension { name, query_id }
                    if name == harness_extension_name() && restored_runtime.tool_backed_start =>
                {
                    Some(query_id.clone())
                }
                _ => None,
            };
            let RestoredAgentRuntime {
                role,
                originator,
                navigation_mode,
                parent_agent,
                tool_backed_start,
                resumable: _,
            } = restored_runtime;
            let peer_entrypoint_endpoint = self
                .session_runtime
                .agent_store
                .agent(agent_id.as_str())
                .and_then(|tree| {
                    tree.metadata().get(&tau_proto::AgentMetadataKey::new(
                        path_crate_harness::subagents_tool::PEER_ENTRYPOINT_AGENT_METADATA_KEY,
                    ))
                })
                .is_some_and(|entry| entry.value == CborValue::Bool(true));
            let persistence = self
                .session_runtime
                .agent_store
                .agent_persistence(agent_id.as_str());
            let bridge_receiver_endpoint = self
                .session_runtime
                .agent_store
                .agent(agent_id.as_str())
                .and_then(|tree| {
                    tree.metadata().get(&tau_proto::AgentMetadataKey::new(
                        super::bridge_receiver::BRIDGE_RECEIVER_AGENT_METADATA_KEY,
                    ))
                })
                .is_some_and(|entry| entry.value == CborValue::Bool(true));
            let restored_compaction = self
                .session_runtime
                .agent_store
                .agent(agent_id.as_str())
                .and_then(tau_core::AgentTree::standalone_compaction_recovery);
            let restored_inference = self
                .session_runtime
                .agent_store
                .agent(agent_id.as_str())
                .and_then(tau_core::AgentTree::inference_dispatch_recovery);
            let restored_response_turn = self
                .session_runtime
                .agent_store
                .agent(agent_id.as_str())
                .and_then(|tree| {
                    tree.response_continuation_outer_turn().or_else(|| {
                        let checkpoint = match &restored_inference {
                            Some(tau_core::InferenceDispatchRecovery::DispatchUncertain(
                                checkpoint,
                            )) => checkpoint,
                            _ => tree.pending_interrupted_inference()?,
                        };
                        if !tree.inference_checkpoint_allows_interrupted_retry(checkpoint)
                            || !tree.is_ancestor_head(
                                checkpoint.through,
                                tree.head()
                                    .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node),
                            )
                        {
                            return None;
                        }
                        tree.interrupted_inference_outer_turn(checkpoint)
                    })
                });
            let restored_output_length = self
                .session_runtime
                .agent_store
                .agent(agent_id.as_str())
                .and_then(tau_core::AgentTree::output_length_continuation_recovery);
            let restored_output_length_spent = self
                .session_runtime
                .agent_store
                .agent(agent_id.as_str())
                .and_then(tau_core::AgentTree::output_length_budget_spent_outer_turn);
            let restored_output_length_terminal = self
                .session_runtime
                .agent_store
                .agent(agent_id.as_str())
                .and_then(tau_core::AgentTree::output_length_terminal_incomplete);
            let dormant_output_length_repair = self
                .session_runtime
                .agent_store
                .agent(agent_id.as_str())
                .and_then(tau_core::AgentTree::output_length_dormant_repair);
            let defer_manual_checkpoint = self
                .session_runtime
                .agent_store
                .agent(agent_id.as_str())
                .map(tau_core::AgentTree::manual_compaction_recoveries)
                .unwrap_or_default()
                .into_iter()
                .any(|recovery| {
                    matches!(
                        recovery,
                        tau_core::ManualCompactionRecovery::Started {
                            requested,
                            outcome: Some(ref outcome),
                            ..
                        } if requested
                            .tool_source()
                            .is_some_and(|source| source.resume_inference)
                            && matches!(
                                outcome.as_ref(),
                                tau_core::ManualCompactionOutcome::Succeeded(_)
                            )
                            && !self.self_compaction_terminal_delivered(&requested)
                    )
                });
            if let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
                conv.identity.agent_id = Some(agent_id.clone());
                conv.identity.head = head;
                conv.identity.originator = originator;
                conv.identity.source_connection =
                    tool_backed_start.then(|| crate::harness::harness_connection_id().clone());
                conv.identity.role = role.clone();
                conv.identity.display_name = display_name.clone();
                conv.identity.persistence = persistence;
                conv.identity.peer_entrypoint_endpoint = peer_entrypoint_endpoint;
                conv.identity.bridge_receiver_endpoint = bridge_receiver_endpoint;
            } else {
                let runtime_incarnation = self.mint_agent_runtime_incarnation();
                let mut conv = Agent::new(
                    cid.clone(),
                    runtime_incarnation,
                    self.session_runtime.current_session_id.clone(),
                    originator,
                    head,
                    tool_backed_start.then(|| crate::harness::harness_connection_id().clone()),
                );
                conv.identity.agent_id = Some(agent_id.clone());
                conv.identity.role = role.clone();
                conv.identity.display_name = display_name.clone();
                conv.identity.persistence = persistence;
                conv.identity.peer_entrypoint_endpoint = peer_entrypoint_endpoint;
                conv.identity.bridge_receiver_endpoint = bridge_receiver_endpoint;
                self.agent_runtime
                    .agent_registry
                    .agents
                    .insert(cid.clone(), conv);
            }
            // Capture detached completion while startup history is pinned.
            // Never synthesize a restored Done work-status report.
            if navigation_mode == tau_proto::AgentNavigationMode::ActiveAuto
                && self
                    .config
                    .accepted_harness_settings
                    .agent_idle_unload()
                    .is_some()
                && self.agent_runtime.agent_registry.agents[&cid]
                    .identity
                    .originator
                    .is_user()
                && self.restored_delegate_finished(&agent_id)
            {
                self.track_delegate(&cid, true);
            }
            // Restoration can synchronously publish successor starts and watch
            // projections. Put the runtime behind discovery before either can
            // initialize context or dispatch against startup's empty routes.
            self.agent_runtime
                .agent_registry
                .session_loaded
                .insert(agent_id.clone());
            if let Some(parent_agent) = parent_agent {
                restored_parent_edges.push((cid.clone(), parent_agent));
            }
            if let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
                conv.identity.restored_tool_backed_start = tool_backed_start;
                if let Some(turn) = restored_response_turn {
                    conv.turn.outer_turn = path_crate_agent::OuterTurnRuntimeState::Active(turn);
                }
                if dormant_output_length_repair.is_none()
                    && let Some(outer_turn_id) = restored_output_length_spent
                {
                    conv.turn.outer_turn =
                        path_crate_agent::OuterTurnRuntimeState::Active(outer_turn_id.clone());
                    conv.turn.output_length_continuation =
                        path_crate_agent::OutputLengthContinuationState::Spent { outer_turn_id };
                }
                if let Some(restored) = restored_output_length {
                    let repair = match restored {
                        tau_core::OutputLengthContinuationRecovery::SteerNeeded {
                            source,
                            successor_agent_prompt_id,
                            outer_turn_id,
                        } => Some((source, successor_agent_prompt_id, outer_turn_id, None)),
                        tau_core::OutputLengthContinuationRecovery::OwnerNeeded {
                            source,
                            successor_agent_prompt_id,
                            outer_turn_id,
                            through,
                        } => Some((
                            source,
                            successor_agent_prompt_id,
                            outer_turn_id,
                            Some(through),
                        )),
                        tau_core::OutputLengthContinuationRecovery::BranchInvalid { .. } => None,
                    };
                    if let Some((source, successor_agent_prompt_id, outer_turn_id, through)) =
                        repair
                    {
                        conv.turn.outer_turn =
                            path_crate_agent::OuterTurnRuntimeState::Active(outer_turn_id.clone());
                        let plan = path_crate_agent::OutputLengthContinuationPlan {
                            agent_prompt_id: successor_agent_prompt_id,
                            owner: tau_proto::OutputLengthContinuationOwner {
                                source_agent_prompt_id: source.agent_prompt_id,
                                outer_turn_id,
                                ordinal: 1,
                            },
                            dispatch: path_crate_agent::InferenceDispatchOwnership {
                                model: source.model,
                                operation: source.operation,
                                activation_cut: source.activation_cut,
                            },
                        };
                        if let Some(through) = through {
                            conv.turn.output_length_continuation =
                                path_crate_agent::OutputLengthContinuationState::OwnerReady(
                                    path_crate_agent::OutputLengthContinuationDispatch {
                                        plan,
                                        through,
                                    },
                                );
                            conv.dispatch.pending_replay_activation = true;
                        } else {
                            conv.turn.output_length_continuation =
                                path_crate_agent::OutputLengthContinuationState::Planned(plan);
                            restored_output_length_steers.push(cid.clone());
                        }
                    }
                }
            }
            if dormant_output_length_repair.is_some() {
                restored_output_length_dormant.push(cid.clone());
            }
            if let Some(query_id) = builtin_query_id {
                self.agent_runtime
                    .agent_registry
                    .pending_builtin_delegates
                    .insert(query_id, agent_id.clone());
            }
            let restored_next_prompt_index = self.next_prompt_index_from_log(agent_id.as_str());
            if let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(&cid)
                && !conv.dispatch.prompt_index_initialized
            {
                conv.dispatch.next_prompt_index = restored_next_prompt_index;
                conv.dispatch.prompt_index_initialized = true;
            }
            self.restore_agent_context_usage(&cid, &agent_id);
            self.agent_runtime
                .agent_registry
                .agent_routes
                .insert(agent_id.clone(), cid.clone());
            if let Some(terminal) = restored_output_length_terminal {
                self.project_agent_watch_provider_state(
                    &cid,
                    terminal.agent_prompt_id,
                    tau_proto::AgentWatchProviderState::TerminalIncomplete {
                        category: tau_proto::AgentWatchProviderCategory::OutputLength,
                        attempt: terminal.provider_attempt.get(),
                    },
                );
            }
            self.agent_runtime
                .agent_registry
                .navigation_modes
                .entry(agent_id.clone())
                .or_insert(navigation_mode);
            let restored_reactive_transaction = match restored_compaction.as_ref() {
                Some(tau_core::StandaloneCompactionRecovery::RejectedAwaitingFailure {
                    started,
                    ..
                }) => Some(&started.transaction_id),
                Some(tau_core::StandaloneCompactionRecovery::AwaitingContextRetreat {
                    failed,
                    ..
                }) => Some(&failed.transaction_id),
                Some(tau_core::StandaloneCompactionRecovery::AwaitingCheckpoint {
                    transaction_id,
                    ..
                }) => Some(transaction_id),
                _ => None,
            };
            if let Some(transaction_id) = restored_reactive_transaction {
                self.project_reactive_compaction_watch_state(&cid, transaction_id);
            }
            match restored_compaction.clone() {
                Some(tau_core::StandaloneCompactionRecovery::AwaitingAutomaticStart {
                    ref decision,
                    finish_committed,
                    ..
                }) => {
                    if let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
                        conv.turn
                            .automatic_compaction
                            .record_decision(decision.transaction_id.clone());
                        if !finish_committed {
                            conv.turn.outer_turn =
                                path_crate_agent::OuterTurnRuntimeState::FinishInFlight(
                                    decision.outer_turn_id.clone(),
                                );
                        }
                    }
                }
                Some(tau_core::StandaloneCompactionRecovery::AwaitingContextRetreat {
                    ref failed,
                    ref plan,
                }) => {
                    self.start_context_retreat_from_plan(&cid, failed, plan.clone());
                }
                Some(
                    tau_core::StandaloneCompactionRecovery::AwaitingOutputLengthContinuation {
                        ref failed,
                        ref started,
                        ref plan,
                    },
                ) => {
                    self.start_local_summary_continuation(&cid, failed, started, plan.clone());
                }
                Some(tau_core::StandaloneCompactionRecovery::RejectedAwaitingFailure {
                    ref started,
                    ref response,
                }) => {
                    if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
                        agent.dispatch.activation_dispatch =
                            path_crate_agent::ActivationDispatchState::Running {
                                id: started.transaction_id.clone(),
                                cut: started.cut,
                                resume_through: started.resume_through,
                                model: started.model.clone(),
                                branch_generation: agent.identity.branch_generation,
                                compact_prompt_id: started.compact_prompt_id.clone(),
                                active_attempt_id: response.agent_prompt_id.clone(),
                            };
                    }
                    self.fail_standalone_compaction(
                        &cid,
                        response,
                        response
                            .standalone_rejection_reason()
                            .expect("replayed standalone rejection was validated"),
                        None,
                    );
                }
                Some(tau_core::StandaloneCompactionRecovery::Blocked {
                    failed: _,
                    compact_prompt_id: _,
                }) => {
                    let pending_reactive = self
                        .session_runtime
                        .agent_store
                        .agent(agent_id.as_str())
                        .and_then(tau_core::AgentTree::inference_dispatch_recovery)
                        .and_then(|recovery| match recovery {
                            tau_core::InferenceDispatchRecovery::ContextRecoveryRequired(
                                checkpoint,
                            ) => Some(checkpoint),
                            _ => None,
                        });
                    if let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
                        // The terminal failure itself leaves no work in flight;
                        // a separately committed legacy reactive plan must
                        // still be claimed locally. Durable failure history,
                        // not activation dispatch, suppresses provider work.
                        conv.dispatch.activation_dispatch = pending_reactive.map_or(
                            path_crate_agent::ActivationDispatchState::None,
                            |checkpoint| {
                                path_crate_agent::ActivationDispatchState::ContextRecoveryPending {
                                    checkpoint,
                                }
                            },
                        );
                    }
                }
                Some(
                    ref recovery @ tau_core::StandaloneCompactionRecovery::AwaitingCheckpoint {
                        ref transaction_id,
                        ..
                    },
                ) if !defer_manual_checkpoint => {
                    let lineage_owner = self
                        .session_runtime
                        .agent_store
                        .agent(agent_id.as_str())
                        .and_then(|tree| {
                            tree.output_length_lineage_owner_for_transaction(transaction_id)
                        });
                    self.stage_restored_compaction_recovery(&cid, recovery)
                        .expect("restored agent exists");
                    if let Some(owner) = lineage_owner
                        && let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(&cid)
                        && let path_crate_agent::ActivationDispatchState::AwaitingCheckpoint {
                            agent_prompt_id,
                            through,
                            dispatch,
                            ..
                        } = &conv.dispatch.activation_dispatch
                    {
                        conv.turn.outer_turn = path_crate_agent::OuterTurnRuntimeState::Active(
                            owner.outer_turn_id.clone(),
                        );
                        conv.turn.output_length_continuation =
                            path_crate_agent::OutputLengthContinuationState::Active(
                                path_crate_agent::OutputLengthContinuationDispatch {
                                    plan: path_crate_agent::OutputLengthContinuationPlan {
                                        agent_prompt_id: agent_prompt_id.clone(),
                                        owner,
                                        dispatch: dispatch.clone(),
                                    },
                                    through: *through,
                                },
                            );
                    }
                }
                Some(tau_core::StandaloneCompactionRecovery::DispatchUncertain(checkpoint)) => {
                    let retry_interrupted = self.stage_interrupted_inference(&cid, &checkpoint);
                    let status_prompt_id = checkpoint.agent_prompt_id.clone();
                    self.prompt_coordination
                        .prompt_runtime
                        .agents
                        .insert(status_prompt_id.clone(), cid.clone());
                    self.prompt_coordination
                        .prompt_runtime
                        .models
                        .insert(status_prompt_id.clone(), checkpoint.model.clone());
                    self.prompt_coordination
                        .prompt_runtime
                        .operations
                        .insert(status_prompt_id.clone(), (checkpoint.operation, true));
                    let restored_lineage_owner = self
                        .session_runtime
                        .agent_store
                        .agent(agent_id.as_str())
                        .and_then(|tree| {
                            tree.output_length_lineage_owner_for_prompt(&checkpoint.agent_prompt_id)
                        });
                    let output_length_uncertain = restored_lineage_owner.is_some();
                    if let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
                        if let Some(owner) = restored_lineage_owner {
                            conv.turn
                                .activate_output_length_checkpoint(&checkpoint, owner);
                        }
                        conv.dispatch.activation_dispatch =
                            path_crate_agent::ActivationDispatchState::DispatchUncertain {
                                owner: path_crate_agent::InferenceCheckpointOwner::Standalone {
                                    id: checkpoint
                                        .transaction_id
                                        .expect("standalone checkpoint has transaction"),
                                },
                                agent_prompt_id: checkpoint.agent_prompt_id,
                                through: checkpoint.through,
                                model: Some(checkpoint.model),
                                operation: Some(checkpoint.operation),
                                activation_cut: Some(checkpoint.activation_cut),
                            };
                    }
                    self.project_agent_watch_provider_state(
                        &cid,
                        status_prompt_id,
                        tau_proto::AgentWatchProviderState::DispatchUncertain {
                            category: tau_proto::AgentWatchProviderCategory::Compaction,
                        },
                    );
                    if retry_interrupted {
                        self.emit_info_important(&format!(
                            "post-compaction inference for restored agent `{cid}` was interrupted; recovering automatically from committed context"
                        ));
                    } else if output_length_uncertain {
                        self.emit_info_important(&format!(
                            "output-length inference for restored agent `{cid}` is uncertain and will not be replayed; select this agent and use :cancel to cancel the current turn, then submit a new prompt"
                        ));
                    } else {
                        self.emit_info_important(&format!(
                            "inference dispatch for restored agent `{cid}` is uncertain; retry explicitly"
                        ));
                    }
                }
                Some(tau_core::StandaloneCompactionRecovery::Interrupted(_)) | None => {}
                Some(tau_core::StandaloneCompactionRecovery::AwaitingCheckpoint { .. }) => {}
            }
            let compaction_blocks_ordinary_inference =
                restored_compaction.as_ref().is_some_and(|recovery| {
                    !matches!(
                        recovery,
                        tau_core::StandaloneCompactionRecovery::Blocked { .. }
                    )
                });
            if !compaction_blocks_ordinary_inference
                && let Some(tau_core::InferenceDispatchRecovery::ContextRecoveryRequired(
                    checkpoint,
                )) = restored_inference.clone()
                && let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(&cid)
            {
                if let Some(owner) = self
                    .session_runtime
                    .agent_store
                    .agent(agent_id.as_str())
                    .and_then(|tree| {
                        tree.output_length_lineage_owner_for_prompt(&checkpoint.agent_prompt_id)
                    })
                {
                    conv.turn
                        .activate_output_length_checkpoint(&checkpoint, owner);
                }
                conv.dispatch.activation_dispatch =
                    path_crate_agent::ActivationDispatchState::ContextRecoveryPending {
                        checkpoint,
                    };
            }
            if !compaction_blocks_ordinary_inference
                && let Some(tau_core::InferenceDispatchRecovery::DispatchUncertain(checkpoint)) =
                    restored_inference.clone()
            {
                let retry_interrupted = self.stage_interrupted_inference(&cid, &checkpoint);
                let status_prompt_id = checkpoint.agent_prompt_id.clone();
                let restored_lineage_owner = self
                    .session_runtime
                    .agent_store
                    .agent(agent_id.as_str())
                    .and_then(|tree| {
                        tree.output_length_lineage_owner_for_prompt(&checkpoint.agent_prompt_id)
                    });
                let output_length_uncertain = restored_lineage_owner.is_some();
                if let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
                    if let Some(owner) = restored_lineage_owner {
                        conv.turn
                            .activate_output_length_checkpoint(&checkpoint, owner);
                    }
                    conv.dispatch.activation_dispatch =
                        path_crate_agent::ActivationDispatchState::DispatchUncertain {
                            owner: match checkpoint.transaction_id {
                                Some(id) => {
                                    path_crate_agent::InferenceCheckpointOwner::Standalone { id }
                                }
                                None => path_crate_agent::InferenceCheckpointOwner::Inference,
                            },
                            agent_prompt_id: checkpoint.agent_prompt_id,
                            through: checkpoint.through,
                            model: Some(checkpoint.model),
                            operation: Some(checkpoint.operation),
                            activation_cut: Some(checkpoint.activation_cut),
                        };
                }
                self.project_agent_watch_provider_state(
                    &cid,
                    status_prompt_id,
                    tau_proto::AgentWatchProviderState::DispatchUncertain {
                        category: tau_proto::AgentWatchProviderCategory::Unknown,
                    },
                );
                if retry_interrupted {
                    self.emit_info_important(&format!(
                        "inference for restored agent `{cid}` was interrupted; recovering automatically from committed context"
                    ));
                } else if output_length_uncertain {
                    self.emit_info_important(&format!(
                        "output-length inference for restored agent `{cid}` is uncertain and will not be replayed; select this agent and use :cancel to cancel the current turn, then submit a new prompt"
                    ));
                } else {
                    self.emit_info_important(&format!(
                        "inference dispatch for restored agent `{cid}` is uncertain; retry explicitly"
                    ));
                }
            }
            let derive_activations = !matches!(
                restored_compaction,
                Some(
                    tau_core::StandaloneCompactionRecovery::AwaitingCheckpoint { .. }
                        | tau_core::StandaloneCompactionRecovery::AwaitingAutomaticStart { .. }
                )
            );
            let replay_message_wakes = self.derive_replay_message_wakes(agent_id.as_str());
            let replay_prompt_activations =
                self.derive_replay_prompt_activations(agent_id.as_str());
            if let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
                if let Some(tree) = self.session_runtime.agent_store.agent(agent_id.as_str()) {
                    let triggers = &mut conv.dispatch.prompt_triggers;
                    triggers.first_live = tree.next_event_seq();
                    triggers
                        .prompts
                        .extend(replay_prompt_activations.iter().map(|occ| occ.source_seq));
                }
                conv.dispatch.pending_message_wakes = replay_message_wakes;
            }
            if derive_activations && !replay_prompt_activations.is_empty() {
                self.prompt_coordination
                    .prompt_runtime
                    .pending_replay_activation_occurrences
                    .insert(cid.clone(), replay_prompt_activations);
            }
            let uncertain_prompt_activation = restored_inference.as_ref().is_some_and(|recovery| {
                let tau_core::InferenceDispatchRecovery::DispatchUncertain(checkpoint) = recovery
                else {
                    return false;
                };
                self.session_runtime
                    .agent_store
                    .agent(agent_id.as_str())
                    .is_some_and(|tree| {
                        tree.marked_inference_has_deferred_prompt_activation(
                            &checkpoint.agent_prompt_id,
                        )
                    })
            });
            let uncertain_with_deferred_activation = !compaction_blocks_ordinary_inference
                && matches!(
                    restored_inference,
                    Some(tau_core::InferenceDispatchRecovery::DispatchUncertain(_))
                )
                && (uncertain_prompt_activation
                    || self
                        .agent_runtime
                        .agent_registry
                        .agents
                        .get(&cid)
                        .is_some_and(|agent| {
                            agent
                                .dispatch
                                .pending_message_wakes
                                .iter()
                                .any(|wake| wake.node_id.is_none())
                        }));
            if uncertain_with_deferred_activation
                && !self
                    .prompt_coordination
                    .prompt_runtime
                    .pending_uncertain_supersessions
                    .contains_key(&cid)
                && let Some(tau_core::InferenceDispatchRecovery::DispatchUncertain(checkpoint)) =
                    restored_inference.clone()
                && let Some(originator) = self
                    .agent_runtime
                    .agent_registry
                    .agents
                    .get(&cid)
                    .map(|agent| agent.identity.originator.clone())
            {
                self.prompt_coordination
                    .prompt_runtime
                    .pending_replay_uncertain_stale
                    .insert(
                        cid.clone(),
                        AgentPromptTerminated {
                            automatic_compaction_decision: None,
                            agent_id: agent_id.clone(),
                            agent_prompt_id: checkpoint.agent_prompt_id,
                            reason: AgentPromptTerminationReason::Stale,
                            originator,
                        },
                    );
            }
            if let Some(tau_core::StandaloneCompactionRecovery::AwaitingAutomaticStart {
                decision,
                cut,
                finish_committed,
            }) = restored_compaction.clone()
            {
                if finish_committed {
                    self.start_eager_automatic_compaction(&cid, decision, cut);
                } else {
                    self.publish_for_agent(
                        &cid,
                        Event::AgentOuterTurnFinished(tau_proto::AgentOuterTurnFinished {
                            automatic_compaction_decision: Some(decision.transaction_id.clone()),
                            agent_id: agent_id.clone(),
                            session_id: self.session_runtime.current_session_id.clone(),
                            outer_turn_id: decision.outer_turn_id,
                            disposition: tau_proto::AgentOuterTurnDisposition::Settled,
                        }),
                    );
                }
            }
            let finish_repair = self
                .session_runtime
                .agent_store
                .agent(agent_id.as_str())
                .and_then(|tree| {
                    tree.exec_final_outer_turn_finish_repair()
                        .or_else(|| tree.output_length_outer_turn_finish_repair())
                        .or_else(|| tree.response_continuation_finish_repair())
                });
            if dormant_output_length_repair.is_none()
                && let Some(outer_turn_id) = finish_repair
            {
                if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
                    agent.turn.outer_turn = path_crate_agent::OuterTurnRuntimeState::FinishInFlight(
                        outer_turn_id.clone(),
                    );
                }
                self.publish_for_agent(
                    &cid,
                    Event::AgentOuterTurnFinished(tau_proto::AgentOuterTurnFinished {
                        automatic_compaction_decision: None,
                        agent_id: agent_id.clone(),
                        session_id: self.session_runtime.current_session_id.clone(),
                        outer_turn_id,
                        disposition: tau_proto::AgentOuterTurnDisposition::Settled,
                    }),
                );
            }
            if let Some(tau_core::StandaloneCompactionRecovery::Interrupted(started)) =
                restored_compaction
            {
                let reason = match &started.trigger {
                    tau_proto::StandaloneCompactionTrigger::AutomaticPreflightFailure {
                        reason,
                        ..
                    }
                    | tau_proto::StandaloneCompactionTrigger::ReactivePreflightFailure {
                        reason,
                        ..
                    } => *reason,
                    _ => tau_proto::StandaloneCompactionFailureReason::Interrupted,
                };
                let batch_parent = self
                    .selected_head_for_agent(&cid)
                    .unwrap_or(tau_proto::AgentHead::Root);
                self.publish_owed_compaction_fact(
                    &cid,
                    batch_parent,
                    Event::AgentStandaloneCompactionFailed(
                        tau_proto::AgentStandaloneCompactionFailed {
                            agent_id: started.agent_id,
                            transaction_id: started.transaction_id,
                            cut: started.cut,
                            reason,
                            resume_through: started.resume_through,
                            context_retreat: None,
                            output_length_continuation: None,
                            error_category: None,
                            incomplete_response: None,
                        },
                    ),
                );
            }
            // A source terminal without a successor checkpoint is safe to
            // resume; a committed checkpoint or compaction owner keeps its
            // established recovery path and never replays ambiguous paid work.
            if matches!(
                restored_inference,
                None | Some(tau_core::InferenceDispatchRecovery::CompletedThrough(_))
            ) && !compaction_blocks_ordinary_inference
            {
                self.resume_interrupted_inference(&cid);
                self.continue_after_committed_response(&cid);
            }
        }
        for (child_cid, parent_agent_id) in restored_parent_edges {
            if let Some(parent_cid) = self
                .agent_runtime
                .agent_registry
                .agent_routes
                .get(parent_agent_id.as_str())
                .cloned()
                && let Some(child) = self.agent_runtime.agent_registry.agents.get_mut(&child_cid)
            {
                child.identity.parent_agent_id = Some(parent_cid);
            }
        }
        for cid in restored_output_length_steers {
            if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
                agent
                    .dispatch
                    .pending_prompts
                    .push_back(PendingPrompt::output_length_continuation());
                agent.turn.turn_state = AgentTurnState::Idle;
            }
            self.fold_pending_prompts_as_steered(&cid);
            self.dispatch_activation_after_publish_idle(&cid);
        }
        for cid in restored_output_length_dormant {
            self.repair_dormant_output_length_lineage(&cid);
        }
        self.restore_standalone_execution_accounting(&events);
        if !self.provider_runtime.model_info.is_empty() {
            self.reconcile_agent_context_usage_models();
        }
        let restored_manual_compactions = self
            .agent_runtime
            .agent_registry
            .agents
            .iter()
            .flat_map(|(cid, agent)| {
                agent
                    .identity
                    .agent_id
                    .as_deref()
                    .and_then(|agent_id| self.session_runtime.agent_store.agent(agent_id))
                    .map(tau_core::AgentTree::manual_compaction_recoveries)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|recovery| (cid.clone(), recovery))
            })
            .collect();
        self.restore_manual_compaction_tools(restored_manual_compactions);
        self.finalize_restored_standalone_costs();
        Ok(())
    }

    /// Rebuild session and agent ledgers from canonical standalone accounting.
    pub(super) fn restore_standalone_execution_accounting(
        &mut self,
        session_events: &[tau_core::PersistedSessionEvent],
    ) {
        let historical_agents = self
            .agent_runtime
            .agent_registry
            .roster_durable_ever_loaded
            .iter()
            .cloned()
            .collect::<Vec<_>>();
        let (leased, inactive): (Vec<_>, Vec<_>) =
            historical_agents.into_iter().partition(|agent_id| {
                self.session_runtime
                    .agent_store
                    .has_managed_persistence_lease(agent_id)
            });
        let relevant = |record: &tau_core::PersistedAgentEvent| {
            matches!(
                record.event,
                Event::AgentStarted(_)
                    | Event::MessageDelivered(_)
                    | Event::ProviderStandaloneExecutionAccounted(_)
                    | Event::ProviderStandaloneExecutionAccountingCorrected(_)
            )
        };
        let mut native_complete = true;
        let mut journals = Vec::new();
        for agent_id in leased {
            let events = match self
                .session_runtime
                .agent_store
                .agent_event_history(agent_id.as_str())
            {
                // Keep the actual first record: only it can establish creation.
                Ok(events) => events
                    .iter()
                    .enumerate()
                    .filter(|(index, record)| *index == 0 || relevant(record))
                    .map(|(_, record)| record.clone())
                    .collect::<Vec<_>>(),
                Err(error) => {
                    self.fail_standalone_accounting_restore(&agent_id, &error.to_string());
                    return;
                }
            };
            journals.push((agent_id, events));
        }
        if !inactive.is_empty() {
            let agents_dir = self.session_runtime.state_dir.join("agents");
            let snapshot = match tau_core::AgentJournalSnapshot::capture(
                &agents_dir,
                inactive.iter().cloned(),
            ) {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    self.fail_standalone_accounting_restore(
                        inactive.first().expect("non-empty inactive journal set"),
                        &error.to_string(),
                    );
                    return;
                }
            };
            for agent_id in inactive {
                let events: Vec<_> = match snapshot
                    .records(&agent_id)
                    .and_then(|records| records.collect())
                {
                    Ok(events) => events,
                    Err(error) => {
                        self.fail_standalone_accounting_restore(&agent_id, &error.to_string());
                        return;
                    }
                };
                // Admission applies to each writer, even in a history-only
                // journal. A partial census cannot rule out a native delivery
                // collision.
                let events =
                    events
                        .into_iter()
                        .filter(|record| {
                            if !self.session_runtime.persistence_owner.as_ref().is_some_and(
                                |owner| {
                                    owner
                                        .authorize_agent_records(
                                            &agent_id,
                                            std::slice::from_ref(record),
                                        )
                                        .is_ok()
                                },
                            ) {
                                native_complete = false;
                                return false;
                            }
                            relevant(record)
                        })
                        .collect();
                journals.push((agent_id, events));
            }
        }
        for (_, events) in &journals {
            for record in events {
                self.enroll_restored_native_publisher(&record.event);
            }
        }
        for record in session_events {
            self.observe_session_native_blocker(&record.event);
        }
        let mut facts = Vec::new();
        for (agent_id, events) in journals {
            let creation = events.first().and_then(|r| {
                matches!(&r.event, Event::AgentStarted(s) if s.agent_id == agent_id)
                    .then_some(r.observation_id)
            });
            for record in &events {
                self.observe_native_base(
                    &agent_id,
                    creation,
                    (record.seq.get(), record.observation_id),
                    &record.event,
                );
            }
            if let Some(Event::AgentStarted(started)) = events.first().map(|entry| &entry.event)
                && started.agent_id == agent_id
            {
                self.record_agent_creator_topology(started);
            }
            facts.extend(events);
        }
        if native_complete {
            self.finish_native_restore();
        } else {
            self.native_history_incomplete();
        }
        for record in facts {
            match record.event {
                Event::ProviderStandaloneExecutionAccounted(accounted)
                    if accounted.session_id == self.session_runtime.current_session_id =>
                {
                    self.fold_committed_standalone_accounting(&accounted, None, false);
                }
                Event::ProviderStandaloneExecutionAccountingCorrected(corrected)
                    if corrected.session_id == self.session_runtime.current_session_id =>
                {
                    self.fold_committed_standalone_accounting_correction(&corrected, None, false);
                }
                _ => {}
            }
        }
    }

    /// Rebuild only the session ledger for a sequence-continuing New/Initial
    /// binding without recreating the prior runtime agent branch.
    pub(super) fn restore_existing_session_accounting_without_runtime_rehydration(&mut self) {
        let events = match self
            .session_runtime
            .store
            .durable_session_history(self.session_runtime.current_session_id.as_str())
        {
            Ok(events) => events,
            Err(error) => {
                self.agent_runtime.agent_registry.roster_valid = false;
                self.emit_harness_failure(&format!(
                    "failed to load session accounting membership: {error}"
                ));
                return;
            }
        };
        self.agent_runtime.agent_registry.roster_durable_ever_loaded = events
            .iter()
            .filter_map(|record| match &record.event {
                Event::SessionAgentLoaded(loaded) if !loaded.ephemeral => {
                    Some(loaded.agent_id.clone())
                }
                _ => None,
            })
            .collect();
        self.restore_standalone_execution_accounting(&events);
        self.finalize_restored_standalone_costs();
    }

    /// Marks session restore invalid when one durable accounting journal cannot
    /// be read as a complete validated snapshot.
    fn fail_standalone_accounting_restore(&mut self, agent_id: &AgentId, error: &str) {
        self.native_history_incomplete();
        self.agent_runtime.agent_registry.roster_valid = false;
        self.emit_harness_failure(&format!(
            "failed to restore standalone accounting for `{agent_id}`: {error}"
        ));
    }

    /// Returns whether lifecycle teardown would discard canonical standalone
    /// accounting that has not reached semantic persistence.
    pub(super) fn has_unsettled_standalone_accounting_publication(&self) -> bool {
        let is_accounting = |event: &Event| {
            matches!(
                event,
                Event::ProviderStandaloneExecutionAccounted(_)
                    | Event::ProviderStandaloneExecutionAccountingCorrected(_)
            )
        };
        !self
            .prompt_coordination
            .standalone_accounting
            .retained
            .is_empty()
            || self
                .runtime_io
                .publication
                .pending_intercept
                .as_ref()
                .is_some_and(|pending| is_accounting(&pending.event))
            || self
                .runtime_io
                .publication
                .deferred
                .iter()
                .any(|pending| is_accounting(pending.event()))
    }

    /// Returns whether one agent still owns any accounting publication or
    /// correction that must settle before endpoint removal.
    pub(super) fn has_unsettled_standalone_accounting_for(&self, cid: &AgentId) -> bool {
        let agent_id = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| agent.identity.agent_id.as_deref());
        let event_matches = |event: &Event| match event {
            Event::ProviderStandaloneExecutionAccounted(accounted) => {
                agent_id == Some(accounted.agent_id.as_str())
            }
            Event::ProviderStandaloneExecutionAccountingCorrected(corrected) => {
                agent_id == Some(corrected.agent_id.as_str())
            }
            _ => false,
        };
        self.prompt_coordination
            .standalone_accounting
            .owners
            .values()
            .any(|owner| &owner.cid == cid)
            || self
                .prompt_coordination
                .standalone_accounting
                .pending_corrections
                .values()
                .any(|pending| &pending.cid == cid)
            || self
                .prompt_coordination
                .standalone_accounting
                .retained
                .values()
                .any(|retained| &retained.cid == cid)
            || self
                .runtime_io
                .publication
                .pending_intercept
                .as_ref()
                .is_some_and(|pending| event_matches(&pending.event))
            || self
                .runtime_io
                .publication
                .deferred
                .iter()
                .any(|pending| event_matches(pending.event()))
    }

    /// Rebuild cold standalone costs after startup has installed final routes.
    pub(super) fn finalize_restored_standalone_costs(&mut self) {
        let costs =
            std::mem::take(&mut self.prompt_coordination.standalone_accounting.pending_costs);
        for (agent_id, increment) in costs {
            self.agent_runtime.agent_registry.cost_ledger.add_increment(
                &agent_id,
                increment,
                &self.agent_runtime.agent_registry.creator_topology,
            );
        }
    }

    /// Restores durable descriptive facts while detaching a completed worker
    /// from the run-local start request that created it.
    pub(super) fn restored_agent_runtime_from_log(&self, agent_id: &str) -> RestoredAgentRuntime {
        let events = self
            .session_runtime.agent_store
            .agent_events(agent_id)
            .inspect_err(|error| {
                tracing::warn!(target: "tau_harness", %agent_id, %error, "failed to load agent events for runtime restore");
            })
            .unwrap_or_default();
        let creation = events.iter().find_map(|record| match &record.event {
            Event::AgentStarted(started) => Some(started),
            _ => None,
        });
        let role = creation
            .map(|started| started.role.clone())
            .filter(|role| self.config.available_roles.contains_key(role));
        let initial_originator = events.iter().find_map(|record| match &record.event {
            Event::AgentPromptSubmitted(submitted) => Some(submitted.originator.clone()),
            Event::ProviderResponseFinished(finished) => Some(finished.originator.clone()),
            Event::ProviderToolResult(result) => Some(result.originator.clone()),
            Event::ToolBackgroundResult(result) => Some(result.originator.clone()),
            Event::ToolBackgroundError(error) => Some(error.originator.clone()),
            _ => None,
        });
        // Submitted prompts are durable authority transitions. Later tool
        // terminals can carry another agent's stamped originator, so they must
        // not override branch classification during restore.
        let historical_originator = events
            .iter()
            .rev()
            .find_map(|record| match &record.event {
                Event::AgentPromptSubmitted(submitted) => Some(submitted.originator.clone()),
                _ => None,
            })
            // Legacy journals can predate durable prompt submissions. Keep
            // their original first-observed fallback semantics.
            .or_else(|| initial_originator.clone())
            // A never-prompted user agent still has a durable user creation fact.
            // Treating it as an extension query would strip its ordinary receiving
            // surface on cold resume, including its exact delegated channel.
            .or_else(|| {
                // Main-less legacy sessions derive their default receiver from
                // actual submitted prompts, never from a side agent's creation.
                (self.main_agent_id().is_some()
                    && matches!(
                        creation.and_then(|s| s.creator.as_ref()),
                        Some(tau_proto::AgentCreator::User)
                    ))
                .then_some(tau_proto::PromptOriginator::User)
            });
        let historical_originator =
            historical_originator.unwrap_or_else(|| tau_proto::PromptOriginator::Extension {
                name: harness_extension_name().clone(),
                query_id: format!("restored-{agent_id}"),
            });
        let startup_dispatch_committed = initial_originator.as_ref().is_some_and(|originator| {
            Self::journal_has_covering_startup_dispatch(&events, creation, originator)
        });
        let completed_worker = startup_dispatch_committed
            && initial_originator.as_ref().is_some_and(|originator| {
                Self::journal_proves_completed_start_agent_worker(&events, creation, originator)
            });
        if completed_worker {
            return RestoredAgentRuntime {
                role,
                originator: tau_proto::PromptOriginator::User,
                navigation_mode: tau_proto::AgentNavigationMode::ActiveAuto,
                parent_agent: None,
                tool_backed_start: false,
                resumable: true,
            };
        }
        let parent_agent = creation.and_then(|started| started.parent_agent.clone());
        let tool_backed_start = creation.is_some_and(|started| {
            matches!(started.creator, Some(tau_proto::AgentCreator::Agent { .. }))
                && started.parent_agent.is_some()
        });
        let peer_entrypoint = creation.is_some_and(|started| {
            started.metadata.iter().any(|metadata| {
                matches!(
                    metadata.key.as_str(),
                    path_crate_harness::subagents_tool::PEER_ENTRYPOINT_AGENT_METADATA_KEY
                        | super::bridge_receiver::BRIDGE_RECEIVER_AGENT_METADATA_KEY
                ) && metadata.value == CborValue::Bool(true)
            })
        });
        let extension_side_request = creation.is_some_and(|started| {
            matches!(
                started.creator,
                Some(tau_proto::AgentCreator::Extension { .. })
            )
        }) || creation
            .is_some_and(|started| started.creator.is_none())
            && matches!(
                initial_originator,
                Some(tau_proto::PromptOriginator::Extension { .. })
            );
        let startup_managed = !peer_entrypoint && (tool_backed_start || extension_side_request);
        let requester_restorable = matches!(
            initial_originator,
            Some(tau_proto::PromptOriginator::Extension { name, .. })
                if name.as_str() == harness_extension_name().as_str()
        );
        let resumable = !startup_managed || startup_dispatch_committed && requester_restorable;
        RestoredAgentRuntime {
            role,
            navigation_mode: default_navigation_mode(&historical_originator),
            originator: historical_originator,
            parent_agent,
            tool_backed_start,
            resumable,
        }
    }

    /// Returns whether one later checkpoint covers the exact canonical initial
    /// startup prompt occurrence on its durable branch.
    fn journal_has_covering_startup_dispatch(
        events: &[tau_core::PersistedAgentEvent],
        creation: Option<&tau_proto::AgentStarted>,
        initial_originator: &tau_proto::PromptOriginator,
    ) -> bool {
        let Some(agent_id) = creation.map(|started| started.agent_id.clone()) else {
            return false;
        };
        let Ok(tree) = tau_core::AgentTree::try_from_events(agent_id.clone(), events) else {
            return false;
        };
        let Some((prompt_index, prompt_head)) =
            events.iter().enumerate().find_map(|(index, record)| {
                let Event::AgentPromptSubmitted(submitted) = &record.event else {
                    return None;
                };
                (submitted.agent_id == agent_id && &submitted.originator == initial_originator)
                    .then(|| tree.node_for_durable_event_seq(record.seq))
                    .flatten()
                    .map(|node_id| (index, tau_proto::AgentHead::Node(node_id)))
            })
        else {
            return false;
        };
        events.iter().skip(prompt_index + 1).any(|record| {
            matches!(
                &record.event,
                Event::AgentInferenceDispatchStarted(checkpoint)
                    if checkpoint.agent_id == agent_id
                        && tree.contains_head_ancestry(prompt_head, checkpoint.through)
            )
        })
    }

    /// Returns whether durable events match a warm side-request terminal path.
    pub(super) fn journal_proves_completed_start_agent_worker(
        events: &[tau_core::PersistedAgentEvent],
        creation: Option<&tau_proto::AgentStarted>,
        historical_originator: &tau_proto::PromptOriginator,
    ) -> bool {
        if !matches!(
            (historical_originator, creation),
            (
                tau_proto::PromptOriginator::Extension { .. },
                Some(tau_proto::AgentStarted {
                    parent_agent: Some(_),
                    ..
                })
            )
        ) {
            return false;
        }
        if events.iter().any(|record| {
            matches!(
                &record.event,
                Event::AgentPromptSubmitted(submitted) if submitted.originator.is_user()
            )
        }) {
            return true;
        }

        let Some(agent_id) = creation.map(|started| started.agent_id.clone()) else {
            return false;
        };
        let Ok(tree) = tau_core::AgentTree::try_from_events(agent_id, events) else {
            return false;
        };
        let message_nodes: HashMap<_, _> = tree
            .nodes()
            .iter()
            .filter_map(|node| match node.entry {
                tau_core::AgentEntry::AgentMessage {
                    durable_event_seq,
                    direction: tau_core::AgentMessageDirection::Inbound,
                    ..
                } => Some((durable_event_seq, node.id)),
                _ => None,
            })
            .collect();
        let mut outstanding_message_nodes = HashSet::new();
        let mut completed = false;
        for (index, record) in events.iter().enumerate() {
            match &record.event {
                Event::AgentMessageReceived(message)
                    if agent_message_activation_class(message).is_some() =>
                {
                    if let Some(node_id) = message_nodes.get(&record.seq) {
                        outstanding_message_nodes.insert(*node_id);
                    }
                    completed = false;
                }
                Event::AgentStandaloneCompactionFailed(failed)
                    if failed.reason != tau_proto::StandaloneCompactionFailureReason::Cancelled
                        && Self::compaction_failure_matches_originator(
                            &events[..index],
                            failed,
                            historical_originator,
                        ) =>
                {
                    completed = outstanding_message_nodes.is_empty();
                }
                Event::ProviderResponseFinished(finished)
                    if finished.originator == *historical_originator
                        && !finished.interrupted_retry
                        && finished.final_status_disposition
                            == tau_proto::FinalStatusDisposition::Accepted
                        && finished.recovery_disposition
                            == tau_proto::ContextRecoveryDisposition::None
                        && !finished
                            .output_items
                            .iter()
                            .any(|item| matches!(item, ContextItem::ToolCall(_)))
                        && let Some(checkpoint) = Self::response_inference_checkpoint(
                            &events[..index],
                            &finished.agent_prompt_id,
                        ) =>
                {
                    let branch: HashSet<_> = tree
                        .branch_node_ids_from(checkpoint.through.as_option())
                        .into_iter()
                        .collect();
                    outstanding_message_nodes.retain(|node_id| !branch.contains(node_id));
                    completed = outstanding_message_nodes.is_empty();
                }
                _ => {}
            }
        }
        completed
    }

    pub(super) fn restore_agent_context_usage(&mut self, cid: &AgentId, agent_id: &AgentId) {
        self.clear_agent_context_usage(cid);
        let restored_context_usage = self.restored_agent_context_usage(agent_id.as_str());
        if let Some((model, input_tokens, cached_tokens, usage_head, usage_prompt_id)) =
            restored_context_usage
            && let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(cid)
        {
            conv.execution.context_input_tokens = Some(input_tokens);
            conv.execution.context_cached_tokens = Some(cached_tokens);
            conv.execution.context_usage_head = usage_head;
            conv.execution.context_usage_model = Some(model.clone());
            conv.execution.context_usage_prompt_id = Some(usage_prompt_id);
            conv.execution.context_percent_used =
                context_window_for_model(&self.provider_runtime.model_info, &model)
                    .map(|window| context_percent_used(input_tokens, window));
        }
    }

    pub(super) fn restored_agent_context_usage(
        &self,
        agent_id: &str,
    ) -> Option<(
        ModelId,
        tau_proto::TokenCount,
        tau_proto::TokenCount,
        Option<tau_proto::NodeId>,
        tau_proto::AgentPromptId,
    )> {
        let tree = self.session_runtime.agent_store.agent(agent_id)?;
        self.agent_context_usage_at(agent_id, tree.head())
    }

    /// Returns the newest model-qualified usage on one selected branch without
    /// crossing a compaction boundary.
    pub(super) fn agent_context_usage_at(
        &self,
        agent_id: &str,
        head: Option<tau_proto::NodeId>,
    ) -> Option<(
        ModelId,
        tau_proto::TokenCount,
        tau_proto::TokenCount,
        Option<tau_proto::NodeId>,
        tau_proto::AgentPromptId,
    )> {
        let tree = self.session_runtime.agent_store.agent(agent_id)?;
        for node_id in tree.branch_node_ids_from(head).into_iter().rev() {
            let node = tree.node(node_id)?;
            match &node.entry {
                tau_core::AgentEntry::Compaction { .. } => return None,
                tau_core::AgentEntry::AssistantResponse { .. }
                    if tree.is_exec_final_node(node_id) =>
                {
                    continue;
                }
                tau_core::AgentEntry::AssistantResponse { usage, .. } => {
                    let usage = usage.as_ref()?;
                    let model = usage.model.as_ref()?;
                    return Some((
                        model.clone(),
                        tau_proto::TokenCount::new(usage.prompt_sent_tokens),
                        tau_proto::TokenCount::new(usage.prompt_cached_tokens),
                        node.parent_id,
                        tree.provider_prompt_for_response_node(node_id)?,
                    ));
                }
                _ => {}
            }
        }
        None
    }
}
