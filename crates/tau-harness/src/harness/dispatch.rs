//! Agent prompt-queue dispatch.
//!
//! Each live agent owns a `pending_prompts` queue. Some internal notices are
//! passive and do not make an idle agent runnable by themselves. The harness
//! has no global agent slot: each durable materialization fact owns one
//! directed live `AgentPromptCreated` provider delivery, and providers
//! serialize their own work. The dispatch logic here drains one non-passive
//! prompt per *runnable* agent and lets providers interleave them.
//!
//! [`Harness::dispatch_user_prompt`] creates/reuses the session's durable user
//! agent and dispatches one interactive submission;
//! [`Harness::dispatch_prompt_for_agent`] is the shared per-agent
//! primitive (also used by side queries spawned via `StartAgentRequest`).
//! [`Harness::try_advance_queue`] is the react-to-state- change drain that
//! picks the next runnable agent and dispatches one prompt from its queue.
//!
//! [`Harness::dispatch_blocked_for`] is the predicate the rest of the harness
//! uses to decide whether to dispatch immediately or queue.

use std::collections::HashSet;
use std::time::Instant;

use tau_proto::{AgentId, Event, SessionId};

use super::interception::OrdinarySteerSuccessor;
use super::prompt_materialization_timing::PrecheckpointMaterializationTiming;
use super::skill_reads::QueuedSkillRead;
use super::start_coordinator::{StartPhase, StartPhaseOwner};
use super::tool_runtime::PromptFoldDisposition;
use crate::agent as path_crate_agent;
use crate::agent::{AgentTurnState, InitialPromptCorrelation, PendingPrompt, PendingPromptSource};
use crate::error::HarnessError;
use crate::harness::{
    AgentPublishCompletion, Harness, InferenceDispatchSelectionError, prompt_acceptance_timing,
};

const NO_PROVIDER_MODELS_MESSAGE: &str = "No provider models are available. Run `tau provider list` to inspect provider status, then configure or enable a provider before submitting another prompt.";

/// Selected user input waiting for passive restore context to commit.
pub(crate) struct RestoreSubmission {
    /// Unpublished notices in original order.
    notices: std::collections::VecDeque<PendingPrompt>,
    /// Original input, including its submission and response authority.
    prompt: PendingPrompt,
    /// Single acceptance trace across the whole dispatch.
    timing: Option<prompt_acceptance_timing::PromptAcceptanceTiming>,
    /// Queue selection made before publishing the first notice.
    fold_suffix: bool,
}

/// Inline commits hand control back to the publishing loop, so even a
/// long list of repaired background calls uses bounded stack space.
pub(crate) enum RestoreProgress {
    Publishing,
    Committed,
    Parked(Box<RestoreSubmission>),
}

/// How a submission may coalesce with inputs still in the queue.
#[derive(Clone, Copy)]
pub(crate) enum PromptSubmissionOrder {
    /// A fresh arrival follows existing eligible queued input.
    Fresh {
        /// Record direct visible-UI admission timing.
        trace_acceptance: bool,
    },
    /// Accepted input resuming after its predecessors. Progress was already
    /// recorded.
    AfterSteer {
        /// Preserve direct visible-UI admission timing.
        trace_acceptance: bool,
    },
    /// A scheduler-selected input already occupied a FIFO slot.
    Queued {
        /// Pull eligible successors only after this input commits.
        fold_suffix: bool,
    },
}

/// One streaming scheduler choice and its already-located non-passive prompt.
pub(crate) struct RunnableAgentSelection {
    /// Selected loaded-agent key in current hash-map encounter order.
    pub(super) agent_id: AgentId,
    /// Exact first non-passive queue position, when prompt work made it
    /// runnable.
    pub(super) prompt_index: Option<usize>,
    /// Initial-prompt correlation cloned once from that exact queue entry.
    pub(super) initial_prompt_correlation: Option<InitialPromptCorrelation>,
    /// Whether the selection probe found a ready selected-branch wake.
    pub(super) had_ready_message_wake: bool,
}

/// Exact streaming-selector work exposed to complexity regression tests.
#[derive(Default)]
struct RunnableSelectionWork {
    /// Loaded agents visited in current encounter order.
    agent_visits: usize,
    /// Prompt queue entries inspected while locating first non-passive work.
    prompt_visits: usize,
    /// Linear selected-wake ancestry probes.
    wake_probes: usize,
    /// Wake records visited by readiness probes.
    wake_visits: usize,
    /// Branch nodes visited by readiness probes.
    wake_branch_visits: usize,
    /// Transient wake-membership buffers allocated by readiness probes.
    wake_probe_buffers: usize,
    /// Maximum candidate records retained concurrently.
    high_retained_candidates: usize,
}

impl Harness {
    pub(crate) fn dispatch_user_prompt(
        &mut self,
        session_id: SessionId,
        text: String,
    ) -> Result<(), HarnessError> {
        let agent_id = self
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
                self.try_create_durable_user_agent(session_id, &role)
            })?;
        self.dispatch_prompt_for_agent(&agent_id, PendingPrompt::human_ui(text))
    }

    /// Publish one pending prompt as an `AgentPromptSubmitted` event on one
    /// agent's branch without dispatching an agent prompt yet.
    ///
    /// Callers that publish additional prompt-bearing events in the same batch
    /// can use this helper and then call
    /// [`Self::dispatch_prompt_after_publish_idle`] once the full batch has
    /// been queued. That keeps interception from sending the agent a prompt
    /// that only contains the first committed user-message event.
    pub(crate) fn publish_pending_prompt_for_agent(
        &mut self,
        agent_id: &AgentId,
        prompt: impl Into<PendingPrompt>,
    ) -> Result<(), HarnessError> {
        let mut prompts = [prompt.into()];
        self.materialize_background_completion_notices(&mut prompts);
        let [prompt] = prompts;
        self.publish_pending_prompt_for_agent_inner(agent_id, prompt, None, true, false, None)
    }

    fn publish_pending_prompt_for_agent_inner(
        &mut self,
        agent_id: &AgentId,
        prompt: PendingPrompt,
        prompt_acceptance: Option<prompt_acceptance_timing::PromptAcceptanceTiming>,
        reset_loop_guard_for_progress: bool,
        fold_queued_suffix: bool,
        predecessor_completion: Option<AgentPublishCompletion>,
    ) -> Result<(), HarnessError> {
        let mut prompt = prompt;
        self.ensure_prompt_activation_observed(agent_id, &mut prompt);
        self.promote_lifecycle_notification_turn(agent_id);
        if reset_loop_guard_for_progress && !prompt.is_internal() {
            self.reset_loop_guard_for_progress(agent_id);
        }
        let target_agent_id = self.ensure_agent_id_for_agent(agent_id).ok_or_else(|| {
            HarnessError::Participant(format!(
                "publish_pending_prompt_for_agent: unknown agent `{agent_id}`"
            ))
        })?;
        let branch_originator = self
            .agent_runtime
            .agent_registry
            .agents
            .get(agent_id)
            .map(|c| c.identity.originator.clone())
            .ok_or_else(|| {
                HarnessError::Participant(format!(
                    "publish_pending_prompt_for_agent: unknown agent `{agent_id}`"
                ))
            })?;
        // Prompt authority belongs to the authenticated submission boundary,
        // not permanently to the request that created the target agent.
        // In particular, a peer auto-start query may create a reusable
        // endpoint, but an attached UI prompt adopts that endpoint as
        // an ordinary user turn. Payload fields cannot assert this
        // authority: only the harness-stamped submission source can.
        let originator = match &prompt.submission_source {
            tau_proto::PromptSubmissionSource::HumanUi if !prompt.is_internal() => {
                tau_proto::PromptOriginator::User
            }
            _ => branch_originator,
        };
        let notify_watchers = prompt.should_notify_watchers();
        let inference_activation = prompt.creates_inference_activation();
        let internal_kind = prompt.internal_kind();
        let completion = predecessor_completion.or_else(|| {
            prompt
                .initial_prompt_correlation
                .clone()
                .map(|correlation| AgentPublishCompletion::InitialPromptSubmission { correlation })
                .or_else(|| {
                    (prompt.ctx_id.is_some() || fold_queued_suffix || prompt.is_loop_guard()).then(
                        || AgentPublishCompletion::SubmittedPrompt {
                            pivot: prompt.pivot().cloned(),
                            ctx_id: prompt.ctx_id.clone(),
                            response_schema: prompt.response_schema.take(),
                            fold_queued_suffix,
                        },
                    )
                })
        });
        let start_operation_id = prompt.start_operation_id;
        let user_response_baseline = prompt.user_response_baseline;
        let tool_runtime_reminder = prompt.tool_runtime_reminder_id();
        let event = Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
            internal_content: prompt.internal_content,
            delayed: false,
            inference_activation,
            agent_id: target_agent_id.clone(),
            text: prompt.text,
            trusted_internal_spans: prompt.trusted_internal_spans,
            message_class: prompt.message_class,
            internal_kind,
            originator,
            submission_source: prompt.submission_source,
            display_name: self.agent_display_name_for_cid(agent_id),
            ctx_id: prompt.ctx_id,
        });
        if let Some(start_id) = start_operation_id {
            self.publish_event_for_agent_with_start_owner(
                agent_id,
                event,
                notify_watchers,
                StartPhaseOwner {
                    start_id,
                    expected_phase: StartPhase::AwaitPromptCommit,
                    expected_event: tau_proto::EventName::AGENT_PROMPT_SUBMITTED,
                },
            );
        } else if let Some(prompt_acceptance) = prompt_acceptance {
            self.publish_event_for_agent_with_prompt_acceptance(
                agent_id,
                event,
                completion,
                prompt_acceptance,
                notify_watchers,
                user_response_baseline,
            );
        } else {
            self.publish_prompt_with_response_baseline(
                agent_id,
                event,
                completion,
                notify_watchers,
                user_response_baseline,
                tool_runtime_reminder,
            );
        }
        Ok(())
    }

    /// Dispatches one prompt for one agent: publishes the
    /// `AgentPromptSubmitted` event (head-bounced via
    /// `publish_for_agent` so it lands on the agent's
    /// branch), enters `AgentThinking`, and asks the agent for a
    /// completion.
    ///
    /// Used for both interactive user prompts on user agents and side-query
    /// prompts spawned by extensions.
    pub(crate) fn dispatch_prompt_for_agent(
        &mut self,
        agent_id: &AgentId,
        prompt: impl Into<PendingPrompt>,
    ) -> Result<(), HarnessError> {
        self.dispatch_prompt_for_agent_inner(
            agent_id,
            prompt.into(),
            PromptSubmissionOrder::Fresh {
                trace_acceptance: false,
            },
        )
    }

    /// Dispatch an immediately admitted visible Human UI prompt with timing.
    pub(super) fn dispatch_prompt_for_agent_with_acceptance_trace(
        &mut self,
        agent_id: &AgentId,
        prompt: PendingPrompt,
    ) -> Result<(), HarnessError> {
        self.dispatch_prompt_for_agent_inner(
            agent_id,
            prompt,
            PromptSubmissionOrder::Fresh {
                trace_acceptance: true,
            },
        )
    }

    /// A fresh arrival may pull older queued inputs. A selected FIFO entry
    /// already has its exact predecessors and must not pull later arrivals.
    pub(super) fn dispatch_prompt_for_agent_inner(
        &mut self,
        agent_id: &AgentId,
        mut prompt: PendingPrompt,
        order: PromptSubmissionOrder,
    ) -> Result<(), HarnessError> {
        if self
            .agent_runtime
            .agent_registry
            .agents
            .get(agent_id)
            .is_none_or(|agent| agent.dispatch.terminating)
        {
            return Err(HarnessError::Participant(format!(
                "agent `{agent_id}` is terminating"
            )));
        }
        if prompt.initial_prompt_correlation.is_some()
            && !self.validate_prompt_render_for_dispatch(agent_id)
        {
            let correlation = prompt
                .initial_prompt_correlation
                .take()
                .expect("checked initial prompt correlation");
            self.fail_initial_prompt_preflight(correlation);
            return Ok(());
        }
        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(agent_id) {
            agent.turn.idle_compaction = None;
        }
        if !prompt.is_internal() && !matches!(order, PromptSubmissionOrder::AfterSteer { .. }) {
            // Remove stale pivots before a fresh arrival folds its
            // predecessors.
            self.reset_loop_guard_for_progress(agent_id);
        }
        let (mut prompt_acceptance, fold_suffix) = match order {
            PromptSubmissionOrder::Fresh { trace_acceptance }
            | PromptSubmissionOrder::AfterSteer { trace_acceptance } => {
                if self.coalesce_before_ordinary_prompt(
                    agent_id,
                    &prompt,
                    PromptSubmissionOrder::AfterSteer { trace_acceptance },
                ) {
                    return Ok(());
                }
                (
                    trace_acceptance.then(prompt_acceptance_timing::PromptAcceptanceTiming::new),
                    false,
                )
            }
            PromptSubmissionOrder::Queued { fold_suffix } => (None, fold_suffix),
        };
        self.record_durable_agent_session_activity(
            agent_id,
            matches!(
                prompt.submission_source,
                tau_proto::PromptSubmissionSource::HumanUi
            ) && !prompt.is_internal()
                && prompt.initial_prompt_correlation.is_none(),
        );
        if let Some(timing) = prompt_acceptance.as_mut() {
            timing.note_precursor_stats();
        }
        // Queue before requesting supersession. Only the exact canonical Stale
        // may release the old owner and make this FIFO item runnable.
        if prompt.creates_inference_activation()
            && !prompt.is_internal()
            && matches!(
                prompt.submission_source,
                tau_proto::PromptSubmissionSource::HumanUi
            )
            && self
                .agent_runtime
                .agent_registry
                .agents
                .get(agent_id)
                .is_some_and(|agent| {
                    agent.dispatch.in_flight_prompt.is_none()
                        && matches!(
                            agent.dispatch.activation_dispatch,
                            path_crate_agent::ActivationDispatchState::DispatchUncertain {
                                owner: path_crate_agent::InferenceCheckpointOwner::Inference,
                                ..
                            }
                        )
                })
        {
            if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(agent_id) {
                agent.dispatch.pending_prompts.push_back(prompt);
            }
            let (admitted_at, _) = self.arm_latest_user_prompt_delivery(agent_id);
            self.process_new_notification_delivery(admitted_at);
            return Ok(());
        }
        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(agent_id) {
            agent.turn.lifecycle_notification_only_turn = false;
        }
        if !prompt.is_internal() {
            let passive_background_prompts =
                self.take_passive_background_completion_prompts_for_user_prompt(agent_id);
            let restore_prompts = self.take_pending_restore_prompts_for_user_prompt(agent_id);
            for passive_prompt in passive_background_prompts {
                self.publish_pending_prompt_for_agent(agent_id, passive_prompt)?;
            }
            if !restore_prompts.is_empty() {
                return self.publish_restore_submission(
                    agent_id,
                    RestoreSubmission {
                        notices: restore_prompts.into(),
                        prompt,
                        timing: prompt_acceptance,
                        fold_suffix,
                    },
                );
            }
        }
        self.materialize_background_completion_notices(std::slice::from_mut(&mut prompt));
        self.publish_selected_prompt(agent_id, prompt, prompt_acceptance, fold_suffix)
    }

    fn publish_selected_prompt(
        &mut self,
        agent_id: &AgentId,
        prompt: PendingPrompt,
        timing: Option<prompt_acceptance_timing::PromptAcceptanceTiming>,
        fold_suffix: bool,
    ) -> Result<(), HarnessError> {
        self.publish_pending_prompt_for_agent_inner(
            agent_id,
            prompt,
            timing,
            false,
            fold_suffix,
            None,
        )?;
        // If the publish parked in interception (or queued behind one
        // that is), defer the agent dispatch until this user-prompt
        // event actually commits. If it committed inline, the helper
        // dispatches now: the AgentTree already reflects the new
        // user message, so the message list assembled inside
        // `send_prompt_to_agent_for` will include it.
        self.drain_publish_idle_dispatches();
        Ok(())
    }

    /// Publish one passive Submitted fact at a time. Keep the remaining
    /// submissions off the steer retry list so they retain their event kind.
    pub(super) fn publish_restore_submission(
        &mut self,
        cid: &AgentId,
        mut submission: RestoreSubmission,
    ) -> Result<(), HarnessError> {
        use std::sync::{Arc, Mutex};

        while let Some(notice) = submission.notices.pop_front() {
            let progress = Arc::new(Mutex::new(RestoreProgress::Publishing));
            let completion = self.ordered_prompt_completion(
                vec![notice.clone()],
                OrdinarySteerSuccessor::Restore(progress.clone()),
            );
            self.publish_pending_prompt_for_agent_inner(
                cid,
                notice,
                None,
                false,
                false,
                Some(completion),
            )?;
            let mut progress = progress.lock().expect("restore progress");
            if !matches!(*progress, RestoreProgress::Committed) {
                *progress = RestoreProgress::Parked(Box::new(submission));
                return Ok(());
            }
        }
        self.publish_selected_prompt(
            cid,
            submission.prompt,
            submission.timing,
            submission.fold_suffix,
        )
    }

    /// Keep selected input behind coalesced context using the existing steer
    /// completion owner. A rejected predecessor cannot become its sibling.
    fn coalesce_before_ordinary_prompt(
        &mut self,
        agent_id: &AgentId,
        prompt: &PendingPrompt,
        order: PromptSubmissionOrder,
    ) -> bool {
        let eligible = prompt.initial_prompt_correlation.is_none()
            && prompt.start_operation_id.is_none()
            // An owner-expanded command already occupied its FIFO slot. Don't
            // fold later arrivals as predecessors when dispatching that slot.
            && prompt.skill_read_reservation.is_none()
            && self
                .agent_runtime
                .agent_registry
                .agents
                .get(agent_id)
                .is_some_and(|agent| {
                    matches!(
                        agent.dispatch.activation_dispatch,
                        path_crate_agent::ActivationDispatchState::None
                    ) && !agent.dispatch.pending_prompts.is_empty()
                        && agent.dispatch.pending_prompts.iter().all(|queued| {
                            queued.initial_prompt_correlation.is_none()
                                && queued.start_operation_id.is_none()
                        })
                });
        if !eligible {
            return false;
        }
        let completion = self.ordinary_steer_successor(prompt.clone(), order);
        self.fold_pending_prompts_as_steered_with_completion(agent_id, Some(completion))
            != PromptFoldDisposition::Empty
    }

    fn ordinary_steer_successor(
        &mut self,
        prompt: PendingPrompt,
        order: PromptSubmissionOrder,
    ) -> AgentPublishCompletion {
        self.ordered_prompt_completion(
            Vec::new(),
            OrdinarySteerSuccessor::Coalesced {
                prompt: Box::new(prompt),
                order,
            },
        )
    }

    fn ordered_prompt_completion(
        &mut self,
        retry_prompts: Vec<PendingPrompt>,
        successor: OrdinarySteerSuccessor,
    ) -> AgentPublishCompletion {
        AgentPublishCompletion::OrdinarySteer {
            batch_id: self
                .prompt_coordination
                .prompt_runtime
                .allocate_ordinary_steer_batch_id(),
            retry_prompts,
            successor: Some(successor),
            resume_suffix_on_commit: false,
        }
    }

    fn has_independent_prompt_owner(prompt: &PendingPrompt) -> bool {
        prompt.initial_prompt_correlation.is_some()
            || prompt.start_operation_id.is_some()
            || prompt.is_output_length_continuation()
    }

    fn owns_queued_response(prompt: &PendingPrompt) -> bool {
        // Steers preserve their raw ctx_id. Pull-only entries do not own an
        // inference, and extension-internal ctx_id values may label steers.
        prompt.creates_inference_activation()
            && (prompt.response_schema.is_some()
                || (prompt.ctx_id.is_some()
                    && !prompt.is_internal()
                    && prompt.submission_source == tau_proto::PromptSubmissionSource::HumanUi))
    }

    fn has_separate_submission_owner(prompt: &PendingPrompt) -> bool {
        Self::has_independent_prompt_owner(prompt) || Self::owns_queued_response(prompt)
    }

    fn requires_skill_preprocessing(prompt: &PendingPrompt) -> bool {
        prompt.skill_read_reservation.is_some() || prompt.expand_user_skill_on_dispatch
    }

    fn ordinary_queue_cut(agent: &path_crate_agent::Agent) -> bool {
        matches!(
            agent.turn.output_length_continuation,
            path_crate_agent::OutputLengthContinuationState::None
                | path_crate_agent::OutputLengthContinuationState::Spent { .. }
        )
    }

    fn plain_queued_steer(prompt: &PendingPrompt) -> bool {
        !Self::has_separate_submission_owner(prompt) && !Self::requires_skill_preprocessing(prompt)
    }

    /// Readiness authorizes the cohort, independently of which input becomes
    /// its final Submitted fact. Reserve stand-alone owners and correlation
    /// boundaries rather than changing them into ordinary steering facts.
    fn queued_submission_index(&self, cid: &AgentId, ready: usize) -> usize {
        let agent = &self.agent_runtime.agent_registry.agents[cid];
        let pending = &agent.dispatch.pending_prompts;
        let ready_prompt = &pending[ready];
        if !Self::ordinary_queue_cut(agent) || Self::has_independent_prompt_owner(ready_prompt) {
            return ready;
        }
        // A finite correlated predecessor can join the authorized cut, but
        // as a submission: steering it would lose its response owner.
        if let Some(index) = pending
            .iter()
            .take(ready)
            .take_while(|p| !Self::has_independent_prompt_owner(p))
            .position(Self::owns_queued_response)
        {
            return index;
        }
        let tail = pending.back().expect("ready entry remains queued");
        if ready_prompt.ctx_id.is_none()
            && ready_prompt.response_schema.is_none()
            && tail.ctx_id.is_none()
            && tail.response_schema.is_none()
            && !tail.is_internal()
            && tail.submission_source == tau_proto::PromptSubmissionSource::HumanUi
            && !Self::has_separate_submission_owner(tail)
            && !Self::requires_skill_preprocessing(tail)
            && pending.iter().take(pending.len() - 1).all(|prompt| {
                Self::plain_queued_steer(prompt)
                    && !matches!(
                        prompt.source,
                        PendingPromptSource::PassiveBackgroundCompletion
                            | PendingPromptSource::PassiveRestoreNotice
                            | PendingPromptSource::LoopGuard(_)
                    )
            })
        {
            pending.len() - 1
        } else {
            ready
        }
    }

    fn queued_predecessor_skill_index(&self, cid: &AgentId, selected: usize) -> Option<usize> {
        let agent = &self.agent_runtime.agent_registry.agents[cid];
        let pending = &agent.dispatch.pending_prompts;
        let selected_prompt = &pending[selected];
        if Self::ordinary_queue_cut(agent)
            && !Self::has_independent_prompt_owner(selected_prompt)
            && pending
                .iter()
                .take(selected)
                .all(|p| !Self::has_separate_submission_owner(p))
        {
            self.fold_skill_index(cid).filter(|index| *index < selected)
        } else {
            None
        }
    }

    fn dispatch_queued_prompt(
        &mut self,
        cid: &AgentId,
        prompt: PendingPrompt,
        index: usize,
    ) -> Result<(), HarnessError> {
        let agent = &self.agent_runtime.agent_registry.agents[cid];
        let pending = &agent.dispatch.pending_prompts;
        let can_fold = !Self::has_independent_prompt_owner(&prompt)
            && Self::ordinary_queue_cut(agent)
            && pending
                .iter()
                .take(index)
                .all(|p| !Self::has_separate_submission_owner(p));
        if can_fold && index != 0 {
            let completion = self.ordinary_steer_successor(
                prompt.clone(),
                PromptSubmissionOrder::Queued { fold_suffix: true },
            );
            if self.fold_ordinary_queue_prefix(cid, index, Some(completion))
                != PromptFoldDisposition::Empty
            {
                return Ok(());
            }
        }
        self.dispatch_prompt_for_agent_inner(
            cid,
            prompt,
            PromptSubmissionOrder::Queued {
                fold_suffix: can_fold,
            },
        )
    }

    /// The mixed cohort ends before the next independently owned submission.
    /// Re-evaluate after recall or skill preprocessing changes the queue.
    pub(super) fn queued_steer_len(&self, cid: &AgentId, tool_continuation: bool) -> usize {
        self.agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .filter(|agent| Self::ordinary_queue_cut(agent))
            .map_or(0, |agent| {
                agent
                    .dispatch
                    .pending_prompts
                    .iter()
                    .take_while(|p| {
                        // InitialPromptSubmission installs next_prompt even for
                        // a steer. Only a tool continuation has no submission
                        // owner of its own that this would overwrite.
                        (tool_continuation && p.initial_prompt_correlation.is_some())
                            || !Self::has_separate_submission_owner(p)
                    })
                    .count()
            })
    }

    /// Drains every runnable agent's pending prompt queue.
    ///
    /// There is no global agent slot. The harness materializes one prompt per
    /// runnable agent (Idle turn state, non-empty queue), appends its compact
    /// fact, directs the transient full request to the selected
    /// provider, and routes responses back via `prompt_agents`.
    ///
    /// Session initialization still happens before prompt dispatch, so
    /// a fresh `chat-*` session can discover AGENTS.md and skills before
    /// the agent sees the first user message.
    ///
    /// Pending extension connections preserve transient startup queueing. Once
    /// every connection and extension activation settles with no provider
    /// models, this drain rejects queued prompts and retires selected-branch
    /// message wakes without creating provider work.
    pub(crate) fn try_advance_queue(&mut self) {
        self.try_advance_queue_for(None);
    }

    /// Advances only the exact agents whose admission-rejected activations
    /// became capacity-ready.
    pub(super) fn try_advance_capacity_rejected_agents(
        &mut self,
        agents: &HashSet<AgentId>,
    ) -> Option<AgentId> {
        self.try_advance_queue_for(Some(agents))
    }

    fn try_advance_queue_for(&mut self, allowed: Option<&HashSet<AgentId>>) -> Option<AgentId> {
        if self.agent_shutdown_requested() {
            return None;
        }
        self.seal_provisional_tool_rounds_at(Instant::now());
        self.refresh_compaction_failure_pauses();
        if !self.session_runtime.turn_state.is_idle()
            || !self.extensions_all_ready()
            || self.extensions.pending_connects != 0
        {
            return None;
        }
        self.try_publish_ready_uncertain_supersessions();
        let mut deferred_agents = HashSet::new();
        loop {
            let has_captured_output_length_owner = self
                .agent_runtime
                .agent_registry
                .agents
                .iter()
                .any(|(agent_id, agent)| {
                    allowed.is_none_or(|allowed| allowed.contains(agent_id))
                        && matches!(
                            agent.turn.output_length_continuation,
                            path_crate_agent::OutputLengthContinuationState::OwnerReady(_)
                        )
                });
            if self.config.selected_model.is_none()
                && self.provider_runtime.model_info.is_empty()
                && !has_captured_output_length_owner
            {
                self.reject_runnable_activations_without_provider_models(allowed);
                return None;
            }
            let mut materialization_timing = PrecheckpointMaterializationTiming::enabled();
            let selection_started = materialization_timing.as_ref().map(|_| Instant::now());
            let Some(selected) = self.next_runnable_agent_excluding(allowed, &deferred_agents)
            else {
                break;
            };
            if let (Some(timing), Some(started)) =
                (materialization_timing.as_mut(), selection_started)
            {
                timing.set_runnable_selection(started.elapsed());
            }
            let agent_id = selected.agent_id;
            if self.refresh_discovery_if_due(&agent_id) {
                deferred_agents.insert(agent_id);
                continue;
            }
            let session_id = self
                .agent_runtime
                .agent_registry
                .agents
                .get(&agent_id)
                .map(|c| c.identity.session_id.clone())
                .expect("runnable agent exists");

            if !self.session_initialized(&session_id) {
                // Reachable only if the bound session somehow lost its
                // `initialized_sessions` entry; treat as a re-init.
                // Init is global, so stop draining until it completes.
                self.start_session_init(session_id, tau_proto::SessionStartReason::Initial);
                return None;
            }

            let has_ready_initial_prompt = selected.initial_prompt_correlation.is_some();
            let output_length_owner_ready = self
                .agent_runtime
                .agent_registry
                .agents
                .get(&agent_id)
                .is_some_and(|agent| {
                    matches!(
                        agent.turn.output_length_continuation,
                        path_crate_agent::OutputLengthContinuationState::OwnerReady(_)
                    )
                });
            let has_durable_activation = output_length_owner_ready
                || !has_ready_initial_prompt
                    && self
                        .agent_runtime
                        .agent_registry
                        .agents
                        .get(&agent_id)
                        .is_some_and(|agent| {
                            agent.dispatch.pending_replay_activation
                                || selected.had_ready_message_wake
                        });
            if has_durable_activation {
                let before_discovery = self.selected_head_for_agent(&agent_id);
                if self.deliver_exec_reset_for_activation(&agent_id)
                    || self.deliver_discovery_for_activation(&agent_id)
                {
                    if self.selected_head_for_agent(&agent_id) != before_discovery {
                        continue;
                    }
                    // Interception or admission still owns publication. Do not
                    // retry a rejected passive append in a tight drain loop.
                    deferred_agents.insert(agent_id);
                    continue;
                }
                // Capture exact pre-fold authority, not a later descendant-head
                // guess. This synchronous retry may fold queued input and claim
                // a checkpoint with a new through node and activation cut.
                let capacity_retry_owner = self
                    .runtime_io
                    .publication
                    .capacity_rejected_activations
                    .get(&agent_id)
                    .filter(|owner| self.capacity_rejected_activation_is_current(&agent_id, owner))
                    .cloned();
                let _ = self.ensure_agent_id_for_agent(&agent_id);
                // A restored continuation already owns an exact through cut.
                // Leave ordinary restore/input notices for the following turn.
                if !output_length_owner_ready {
                    let restore_prompts =
                        self.take_pending_restore_prompts_for_user_prompt(&agent_id);
                    if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&agent_id)
                    {
                        agent.dispatch.pending_prompts.extend(restore_prompts);
                    }
                    self.fold_pending_prompts_as_steered(&agent_id);
                }
                let selected_wakes = self.selected_branch_wake_view(&agent_id);
                if !output_length_owner_ready {
                    let preflight_started = materialization_timing.as_ref().map(|_| Instant::now());
                    if !self.validate_prompt_render_for_dispatch(&agent_id) {
                        deferred_agents.insert(agent_id);
                        continue;
                    }
                    if let (Some(timing), Some(started)) =
                        (materialization_timing.as_mut(), preflight_started)
                    {
                        timing.set_preflight(started.elapsed());
                    }
                }
                if !output_length_owner_ready {
                    use super::provider_closed_boundary::BoundaryOutcome;
                    match self.arbitrate_inference_boundary(&agent_id, before_discovery) {
                        BoundaryOutcome::Ordinary
                        | BoundaryOutcome::NoRequest
                        | BoundaryOutcome::TerminalCommitted => {}
                        BoundaryOutcome::Blocked(_)
                        | BoundaryOutcome::TerminalPending
                        | BoundaryOutcome::StartSubmitted => {
                            if allowed.is_some() {
                                return Some(agent_id);
                            }
                            deferred_agents.insert(agent_id);
                            continue;
                        }
                    }
                }
                if let Some(activation_class) = selected_wakes
                    .as_ref()
                    .and_then(|view| view.activation_class())
                    && let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&agent_id)
                {
                    agent.turn.lifecycle_notification_only_turn = activation_class
                        == path_crate_agent::AgentMessageActivationClass::IsolatedWatchNotification;
                }
                // Without an actual new fold the retry still owns the original
                // checkpoint's cut, even when passive context follows its
                // source.
                let captured_activation_cut = capacity_retry_owner
                    .as_ref()
                    .filter(|owner| self.selected_head_for_agent(&agent_id) == Some(owner.through))
                    .map(|owner| owner.activation_cut)
                    .or_else(|| {
                        self.agent_runtime
                            .agent_registry
                            .agents
                            .get(&agent_id)
                            .and_then(|agent| {
                                let durable_agent_id = agent.identity.agent_id.as_deref()?;
                                agent
                                    .identity
                                    .head
                                    .and_then(|head| {
                                        self.session_runtime
                                            .agent_store
                                            .agent(durable_agent_id)?
                                            .node(head)
                                    })
                                    .and_then(|node| node.parent_id)
                                    .map(tau_proto::AgentHead::Node)
                                    .or(Some(tau_proto::AgentHead::Root))
                            })
                    });
                let selection = match self.select_inference_dispatch_with_wake_view(
                    &agent_id,
                    captured_activation_cut,
                    selected_wakes.as_ref(),
                ) {
                    Ok(selection) => selection,
                    Err(InferenceDispatchSelectionError::MissingModel) => {
                        let role_name = self.role_name_for_agent_id(&agent_id);
                        self.emit_info(&format!(
                                "role `{role_name}` has no available model — use :role to pick a role, :model <provider>/<model> to pick an agent model, or enable a provider"
                            ));
                        self.set_agent_turn_state(
                            &agent_id,
                            path_crate_agent::AgentTurnState::Idle,
                        );
                        self.fail_start_dispatch_for_agent(
                            &agent_id,
                            tau_proto::AgentStartFailure::DispatchRejected,
                        );
                        return None;
                    }
                    Err(InferenceDispatchSelectionError::OutputLengthBranchInvalid) => {
                        self.cancel_provider_retry(&agent_id, None);
                        self.release_provider_attempt_for_agent(&agent_id);
                        self.fail_start_dispatch_for_agent(
                            &agent_id,
                            tau_proto::AgentStartFailure::DispatchRejected,
                        );
                        self.repair_dormant_output_length_lineage(&agent_id);
                        return None;
                    }
                    Err(InferenceDispatchSelectionError::MissingActivationCut) => {
                        self.fail_start_dispatch_for_agent(
                            &agent_id,
                            tau_proto::AgentStartFailure::DispatchRejected,
                        );
                        return None;
                    }
                };
                self.record_durable_agent_session_activity(&agent_id, false);
                if !self.prepare_inference_attempt(&agent_id, &selection) {
                    deferred_agents.insert(agent_id);
                    continue;
                }
                let Some(checkpoint) = self.claim_inference_checkpoint(&agent_id, selection) else {
                    self.fail_start_dispatch_for_agent(
                        &agent_id,
                        tau_proto::AgentStartFailure::DispatchRejected,
                    );
                    continue;
                };
                if checkpoint.selection.operation == tau_proto::PromptOperation::Inference
                    && let Some(timing) = materialization_timing.take()
                {
                    self.prompt_coordination
                        .prompt_runtime
                        .pending_materialization_timings
                        .insert(checkpoint.agent_prompt_id.clone(), timing);
                }
                let started = tau_proto::AgentInferenceDispatchStarted {
                    agent_id: checkpoint.durable_agent_id,
                    transaction_id: None,
                    agent_prompt_id: checkpoint.agent_prompt_id,
                    through: checkpoint.through,
                    model: checkpoint.selection.model,
                    operation: checkpoint.selection.operation,
                    activation_cut: checkpoint.selection.activation_cut,
                    output_length_continuation: checkpoint.output_length_continuation,
                };
                // Transfer only the unchanged, validated retry owner to the
                // checkpoint claimed by this fold. Publication still consumes
                // it only on an exact committed checkpoint
                // match; interception or another Full must not
                // lose the retry obligation.
                if let Some(rejected) = capacity_retry_owner
                    && rejected.agent_id == started.agent_id
                    && rejected.transaction_id == started.transaction_id
                    && rejected.model == started.model
                    && rejected.operation == started.operation
                    && rejected.output_length_continuation == started.output_length_continuation
                    && let Some(retained) = self
                        .runtime_io
                        .publication
                        .capacity_rejected_activations
                        .get_mut(&agent_id)
                    && retained == &rejected
                {
                    *retained = started.clone();
                }
                self.publish_for_agent(
                    &agent_id,
                    tau_proto::Event::AgentInferenceDispatchStarted(started),
                );
                if allowed.is_some()
                    || self
                        .runtime_io
                        .publication
                        .capacity_rejected_activations
                        .contains_key(&agent_id)
                {
                    return Some(agent_id);
                }
                continue;
            }

            let ready_index = selected.prompt_index.expect("selected FIFO entry");
            let submission_index = self.queued_submission_index(&agent_id, ready_index);
            let skill_index = self
                .queued_predecessor_skill_index(&agent_id, submission_index)
                .unwrap_or(submission_index);
            match self.reserve_queued_skill(&agent_id, skill_index) {
                QueuedSkillRead::NotNeeded => {}
                QueuedSkillRead::Pending => {
                    deferred_agents.insert(agent_id);
                    continue;
                }
                QueuedSkillRead::Rejected => continue,
            }
            let mut prompt = self
                .pop_runnable_prompt_at(&agent_id, submission_index)
                .expect("runnable agent has a prompt");
            let initial_prompt_correlation = selected.initial_prompt_correlation;
            if let Err(message) = self.resolve_pending_user_skill_for_agent(&agent_id, &mut prompt)
            {
                self.reject_removed_skill(
                    &agent_id,
                    submission_index,
                    prompt,
                    tau_proto::AgentPromptFailureStage::Preprocessing,
                    &message,
                );
                continue;
            }
            if let Err(error) = self.dispatch_queued_prompt(&agent_id, prompt, submission_index) {
                self.emit_harness_failure(&format!("failed to dispatch queued prompt: {error}"));
                if let Some(correlation) = initial_prompt_correlation {
                    self.publish_initial_prompt_failed(
                        correlation,
                        tau_proto::AgentPromptFailureStage::Submission,
                        "failed to submit initial prompt",
                    );
                }
                // Reset the agent so it doesn't wedge as
                // AgentThinking with no in-flight prompt.
                if let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(&agent_id) {
                    conv.dispatch.in_flight_prompt = None;
                }
                self.set_agent_turn_state(&agent_id, AgentTurnState::Idle);
            }
        }
        None
    }

    /// Activate exact replay occurrences after restore installed all runtime
    /// handlers and routes.
    pub(crate) fn activate_replayed_prompt_occurrences(&mut self) {
        let pending_stale = std::mem::take(
            &mut self
                .prompt_coordination
                .prompt_runtime
                .pending_replay_uncertain_stale,
        );
        for (cid, terminated) in pending_stale {
            self.publish_event_for_agent(
                &cid,
                None,
                tau_proto::Event::AgentPromptTerminated(terminated),
            );
        }
        let pending = std::mem::take(
            &mut self
                .prompt_coordination
                .prompt_runtime
                .pending_replay_activation_occurrences,
        );
        for (cid, occurrences) in pending {
            if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
                agent.dispatch.pending_replay_activation = false;
            }
            for occurrence in occurrences {
                self.enqueue_committed_activation_occurrence(
                    cid.clone(),
                    occurrence.source_seq,
                    occurrence.node_id().map(tau_proto::AgentHead::Node),
                );
            }
        }
        self.process_notification_delivery_deadlines_at(Instant::now());
        self.drain_publish_idle_dispatches();
    }

    /// Terminalize runnable prompt and message activations after provider
    /// startup has settled with no published models.
    fn reject_runnable_activations_without_provider_models(
        &mut self,
        allowed: Option<&HashSet<AgentId>>,
    ) {
        let runnable_agents = self
            .agent_runtime
            .agent_registry
            .agents
            .keys()
            .filter(|agent_id| {
                allowed.is_none_or(|allowed| allowed.contains(*agent_id))
                    && self
                        .agent_runtime
                        .agent_registry
                        .agents
                        .get(*agent_id)
                        .is_some_and(|agent| {
                            let kind = self.notification_deadline_kind_for(agent_id);
                            agent
                                .dispatch
                                .pending_prompts
                                .iter()
                                .any(|prompt| prompt.is_runnable_at(kind, Instant::now()))
                                || agent.dispatch.pending_replay_activation
                                || self.has_ready_message_wake_on_selected_branch(agent_id)
                        })
            })
            .cloned()
            .collect::<Vec<_>>();

        for agent_id in runnable_agents {
            if self.fail_start_dispatch_for_agent(
                &agent_id,
                tau_proto::AgentStartFailure::DispatchRejected,
            ) {
                continue;
            }
            let pending = self
                .agent_runtime
                .agent_registry
                .agents
                .get_mut(&agent_id)
                .expect("collected runnable agent must remain loaded")
                .dispatch
                .pending_prompts
                .drain(..)
                .collect::<Vec<_>>();
            let kind = self.notification_deadline_kind_for(&agent_id);
            let (rejected, retained): (Vec<_>, Vec<_>) = pending
                .into_iter()
                .partition(|prompt| prompt.is_runnable_at(kind, Instant::now()));
            self.agent_runtime
                .agent_registry
                .agents
                .get_mut(&agent_id)
                .expect("collected runnable agent must remain loaded")
                .dispatch
                .pending_prompts
                .extend(retained);

            for prompt in rejected {
                if let Some(correlation) = prompt.initial_prompt_correlation {
                    self.publish_initial_prompt_failed(
                        correlation,
                        tau_proto::AgentPromptFailureStage::Submission,
                        NO_PROVIDER_MODELS_MESSAGE,
                    );
                } else if let Some(public_agent_id) = self.ensure_agent_id_for_agent(&agent_id) {
                    self.publish_event(
                        Some(crate::harness::harness_connection_id()),
                        Event::AgentPromptRejected(tau_proto::AgentPromptRejected {
                            class_index: None,
                            agent_id: public_agent_id,
                            message_class: prompt.message_class,
                            message: NO_PROVIDER_MODELS_MESSAGE.to_owned(),
                        }),
                    );
                }
            }

            let rejects_message_activation = self
                .agent_runtime
                .agent_registry
                .agents
                .get(&agent_id)
                .is_some_and(|agent| agent.dispatch.pending_replay_activation)
                || self.has_ready_message_wake_on_selected_branch(&agent_id);
            if rejects_message_activation {
                let through = self
                    .agent_runtime
                    .agent_registry
                    .agents
                    .get(&agent_id)
                    .and_then(|agent| agent.identity.head)
                    .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node);
                self.acknowledge_message_wakes_through(&agent_id, through);
                self.emit_harness_failure(NO_PROVIDER_MODELS_MESSAGE);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn next_runnable_agent(
        &self,
        allowed: Option<&HashSet<AgentId>>,
    ) -> Option<RunnableAgentSelection> {
        self.next_runnable_agent_excluding(allowed, &HashSet::new())
    }

    /// Selects one runnable agent while excluding render failures already seen
    /// by the current drain pass.
    fn next_runnable_agent_excluding(
        &self,
        allowed: Option<&HashSet<AgentId>>,
        excluded: &HashSet<AgentId>,
    ) -> Option<RunnableAgentSelection> {
        self.next_runnable_agent_inner::<false>(
            allowed,
            excluded,
            &mut RunnableSelectionWork::default(),
        )
    }

    /// Runs the production selector with exact work accounting.
    #[cfg(test)]
    pub(crate) fn next_runnable_agent_measured(
        &self,
        allowed: Option<&HashSet<AgentId>>,
    ) -> (Option<RunnableAgentSelection>, [usize; 8]) {
        let mut work = RunnableSelectionWork::default();
        let selected = self.next_runnable_agent_inner::<true>(allowed, &HashSet::new(), &mut work);
        (
            selected,
            [
                work.agent_visits,
                work.prompt_visits,
                work.wake_probes,
                work.wake_visits,
                work.wake_branch_visits,
                work.wake_probe_buffers,
                work.high_retained_candidates,
                0,
            ],
        )
    }

    /// Implements current-order selection without collecting runnable agents.
    fn next_runnable_agent_inner<const MEASURE: bool>(
        &self,
        allowed: Option<&HashSet<AgentId>>,
        excluded: &HashSet<AgentId>,
        work: &mut RunnableSelectionWork,
    ) -> Option<RunnableAgentSelection> {
        let mut first = None;
        for (agent_id, conv) in &self.agent_runtime.agent_registry.agents {
            if MEASURE {
                work.agent_visits += 1;
            }
            let startup_blocks_other_activation = self
                .agent_runtime
                .agent_registry
                .start_coordinator
                .agents
                .get(agent_id)
                .and_then(|start_id| {
                    self.agent_runtime
                        .agent_registry
                        .start_coordinator
                        .operations
                        .get(start_id)
                })
                .is_some_and(|operation| operation.phase != StartPhase::AwaitDispatchCommit);
            if conv.dispatch.turn_not_before.is_some()
                || matches!(
                    conv.turn.output_length_continuation,
                    path_crate_agent::OutputLengthContinuationState::Planned(_)
                        | path_crate_agent::OutputLengthContinuationState::OwnerPending(_)
                )
                || startup_blocks_other_activation
                || self.inference_compaction_failure(agent_id, None).is_some()
                || excluded.contains(agent_id)
                || allowed.is_some_and(|allowed| !allowed.contains(agent_id))
                || (allowed.is_none()
                    && self
                        .runtime_io
                        .publication
                        .capacity_rejected_activations
                        .contains_key(agent_id))
                || !matches!(conv.turn.turn_state, AgentTurnState::Idle)
                // A ready message can checkpoint directly from this queue.
                // Wait for the old finish just as deferred dispatch does.
                || conv.turn.outer_turn.finish_pending()
                || conv.dispatch.terminating
                || !matches!(
                    conv.dispatch.activation_dispatch,
                    crate::agent::ActivationDispatchState::None
                )
                || self.has_retained_output_length_repair(agent_id)
                || self.publication_blocks_queue_selection(agent_id, allowed.is_some())
                || self.agent_has_open_foreground_tool_round(agent_id)
            {
                continue;
            }

            let deadline_kind = self.notification_deadline_kind_for(agent_id);
            let non_passive =
                conv.dispatch
                    .pending_prompts
                    .iter()
                    .enumerate()
                    .find(|(_, prompt)| {
                        if MEASURE {
                            work.prompt_visits += 1;
                        }
                        prompt.is_runnable_at(deadline_kind, Instant::now())
                    });
            let prompt_index = non_passive.as_ref().map(|(index, _)| *index);
            let initial_prompt_correlation = non_passive
                .as_ref()
                .and_then(|(_, prompt)| prompt.initial_prompt_correlation.as_ref());
            if !self.agent_context_ready_for(agent_id)
                || conv.dispatch.discovery_fold_pending
                || (initial_prompt_correlation.is_some()
                    && !self.agent_initialization_ready_for(agent_id))
            {
                continue;
            }
            let had_ready_message_wake =
                if prompt_index.is_none() && !conv.dispatch.pending_replay_activation {
                    let probe = self.selected_branch_wake_probe_for_kind(agent_id, deadline_kind);
                    if MEASURE {
                        work.wake_probes += 1;
                        if let Some(probe) = &probe {
                            work.wake_visits += probe.wakes;
                            work.wake_branch_visits += probe.branch_nodes;
                            work.wake_probe_buffers += probe.owned_buffers;
                        }
                    }
                    let ready = probe.is_some_and(|probe| probe.ready);
                    if !ready {
                        continue;
                    }
                    Some(true)
                } else {
                    None
                };
            let output_length_owner_ready = matches!(
                conv.turn.output_length_continuation,
                path_crate_agent::OutputLengthContinuationState::OwnerReady(_)
            );
            if output_length_owner_ready {
                if MEASURE {
                    work.high_retained_candidates = 1;
                }
                return Some(self.finish_runnable_selection::<MEASURE>(
                    agent_id,
                    prompt_index,
                    initial_prompt_correlation,
                    had_ready_message_wake,
                    work,
                ));
            }
            if first.is_none() {
                first = Some((
                    agent_id,
                    prompt_index,
                    initial_prompt_correlation,
                    had_ready_message_wake,
                ));
                if MEASURE {
                    work.high_retained_candidates = 1;
                }
            }
        }
        first.map(
            |(agent_id, prompt_index, initial_prompt_correlation, had_ready_message_wake)| {
                self.finish_runnable_selection::<MEASURE>(
                    agent_id,
                    prompt_index,
                    initial_prompt_correlation,
                    had_ready_message_wake,
                    work,
                )
            },
        )
    }

    /// A validated capacity re-plan may fold new input ahead of the selected
    /// debt. Leave its queue entries intact until a successor actually commits.
    fn publication_blocks_queue_selection(&self, cid: &AgentId, capacity_retry: bool) -> bool {
        if capacity_retry
            && self
                .runtime_io
                .publication
                .capacity_rejected_activations
                .get(cid)
                .is_some_and(|owner| self.capacity_rejected_activation_is_current(cid, owner))
        {
            self.has_ordered_prompt_batch(cid) || self.manual_fact_blocks_capacity_retry(cid)
        } else {
            self.has_deferred_prompt_dispatch_for(cid)
        }
    }

    /// Clones only the winner and resolves its deferred selected-wake probe.
    fn finish_runnable_selection<const MEASURE: bool>(
        &self,
        agent_id: &AgentId,
        prompt_index: Option<usize>,
        initial_prompt_correlation: Option<&InitialPromptCorrelation>,
        known_ready_message_wake: Option<bool>,
        work: &mut RunnableSelectionWork,
    ) -> RunnableAgentSelection {
        let had_ready_message_wake = if initial_prompt_correlation.is_some() {
            false
        } else if let Some(ready) = known_ready_message_wake {
            ready
        } else {
            let probe = self.selected_branch_wake_probe(agent_id);
            if MEASURE {
                work.wake_probes += 1;
                if let Some(probe) = &probe {
                    work.wake_visits += probe.wakes;
                    work.wake_branch_visits += probe.branch_nodes;
                    work.wake_probe_buffers += probe.owned_buffers;
                }
            }
            probe.is_some_and(|probe| probe.ready)
        };
        RunnableAgentSelection {
            agent_id: agent_id.clone(),
            prompt_index,
            initial_prompt_correlation: initial_prompt_correlation.cloned(),
            had_ready_message_wake,
        }
    }

    pub(super) fn pop_runnable_prompt_at(
        &mut self,
        agent_id: &AgentId,
        index: usize,
    ) -> Option<PendingPrompt> {
        let conv = self.agent_runtime.agent_registry.agents.get_mut(agent_id)?;
        conv.dispatch.pending_prompts.remove(index)
    }

    /// Project one accepted durable-agent activation into its session's
    /// best-effort retention hint, timing only authenticated UI prompt
    /// dispatch.
    fn record_durable_agent_session_activity(
        &mut self,
        agent_id: &AgentId,
        trace_human_ui_prompt_acceptance: bool,
    ) {
        let Some(session_id) = self
            .agent_runtime
            .agent_registry
            .agents
            .get(agent_id)
            .and_then(|agent| {
                agent
                    .identity
                    .persistence
                    .is_durable()
                    .then(|| agent.identity.session_id.clone())
            })
        else {
            return;
        };
        if trace_human_ui_prompt_acceptance {
            let started = Instant::now();
            let result = self
                .session_runtime
                .store
                .record_session_activity(session_id.as_str());
            tracing::trace!(
                target: "tau_harness::prompt_acceptance",
                stage = "session_meta_touch",
                agent_id = %agent_id,
                result_class = if result.is_ok() { "success" } else { "failure" },
                session_meta_touch_us = started.elapsed().as_micros(),
                "content-free prompt acceptance precursor"
            );
        } else {
            let _ = self
                .session_runtime
                .store
                .record_session_activity(session_id.as_str());
        }
    }

    /// True when a fresh prompt for one agent should *not* be sent
    /// immediately. Two layers of gating:
    /// - global: selected role has no resolved model, harness mid-init,
    ///   extensions not yet `Ready`;
    /// - per-agent: that agent already has a prompt in flight, is waiting on
    ///   tool results, or has a latent dispatch parked behind interception.
    pub(crate) fn dispatch_blocked_for(&self, agent_id: &AgentId) -> bool {
        if self.config.selected_model.is_none()
            || self.inference_compaction_failure(agent_id, None).is_some()
            || !self.session_runtime.turn_state.is_idle()
            || self.extensions.resolving_initial_collisions
            || !self.extensions_all_ready()
            || !self.agent_context_ready_for(agent_id)
        {
            return true;
        }
        match self.agent_runtime.agent_registry.agents.get(agent_id) {
            Some(conv) => {
                conv.dispatch.terminating
                    || conv.turn.outer_turn.finish_pending()
                    || matches!(
                        conv.turn.output_length_continuation,
                        path_crate_agent::OutputLengthContinuationState::Planned(_)
                            | path_crate_agent::OutputLengthContinuationState::OwnerReady(_)
                            | path_crate_agent::OutputLengthContinuationState::OwnerPending(_)
                    )
                    || self.has_retained_output_length_repair(agent_id)
                    || conv.dispatch.discovery_fold_pending
                    // Fresh dispatch steers all predecessors. Let queue
                    // selection preserve an earlier response owner instead.
                    || conv.dispatch.pending_prompts.iter().any(|prompt| {
                        prompt.skill_read_reservation.is_some() || Self::owns_queued_response(prompt)
                    })
                    || conv.dispatch.in_flight_prompt.is_some()
                    || !matches!(
                        conv.dispatch.activation_dispatch,
                        crate::agent::ActivationDispatchState::None
                    )
                    || !matches!(conv.turn.turn_state, AgentTurnState::Idle)
                    || self.has_deferred_prompt_dispatch_for(agent_id)
                    || self.agent_has_open_foreground_tool_round(agent_id)
            }
            None => true,
        }
    }
}
