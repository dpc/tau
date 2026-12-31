//! Arbitrate a queued manual request and ordinary dispatch before checkpoint
//! admission.

use super::*;

/// A read-only choice at the boundary. Planning never reserves prompt ids or
/// publishes a failure; the caller executes at most one chosen publication.
enum ManualBoundaryPlan {
    NoRequest,
    Blocked(BoundaryBlocker),
    Reject {
        failed: tau_proto::AgentManualCompactionRequestFailed,
        ui: bool,
    },
    Start {
        started: Box<tau_proto::AgentStandaloneCompactionStarted>,
        parent: tau_proto::AgentHead,
    },
}

#[derive(Debug, Eq, PartialEq)]
pub(super) enum BoundaryBlocker {
    ProviderDiscovery,
    InterruptedInference,
    AutomaticPredecessor,
    RetainedPublication,
}

/// Outcome of one scheduling pass. A pre-start terminal does not consume the
/// inference owner; reconsider it only after the terminal commits.
#[derive(Debug, Eq, PartialEq)]
pub(super) enum BoundaryOutcome {
    NoRequest,
    Ordinary,
    Blocked(BoundaryBlocker),
    StartSubmitted,
    TerminalPending,
    TerminalCommitted,
}

/// A manual recheck may transfer selected work but cannot authorize a new
/// checkpoint. An ordinary preflight already has independent dispatch
/// authority.
#[derive(Clone, Copy)]
enum BoundaryIntent {
    RecheckManual,
    Dispatch,
}

#[derive(Debug, Eq, PartialEq)]
enum BoundaryChoice {
    NoWork,
    WaitForAutomatic,
    StartAutomatic(tau_proto::AutomaticCompactionDecision, tau_proto::AgentHead),
    Manual(ManualCompactionRequestKey, Option<tau_proto::AgentHead>),
    Ordinary(Option<tau_proto::AgentHead>),
}

impl BoundaryChoice {
    fn choose(
        intent: BoundaryIntent,
        owner: Option<tau_proto::AgentHead>,
        automatic: Option<(
            tau_proto::AutomaticCompactionDecision,
            tau_proto::AgentHead,
            bool,
        )>,
        manual: Option<ManualCompactionRequestKey>,
    ) -> Self {
        match (automatic, intent, manual) {
            (Some((decision, cut, true)), BoundaryIntent::Dispatch, _) => {
                Self::StartAutomatic(decision, cut)
            }
            (Some(_), _, _) => Self::WaitForAutomatic,
            (None, _, Some(key)) => Self::Manual(key, owner),
            (None, BoundaryIntent::Dispatch, None) => Self::Ordinary(owner),
            (None, BoundaryIntent::RecheckManual, None) => Self::NoWork,
        }
    }
}

impl Harness {
    /// Recheck the queued manual contender without manufacturing inference.
    pub(super) fn try_start_queued_ui_compaction(&mut self, cid: &AgentId) -> BoundaryOutcome {
        let owner = self.selected_activation_watermark(cid);
        self.run_provider_closed_boundary(cid, BoundaryIntent::RecheckManual, owner)
    }

    fn queued_ui_request(&self, cid: &AgentId) -> Option<ManualCompactionRequestKey> {
        let target = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)?
            .identity
            .agent_id
            .as_deref()?;
        self.prompt_coordination
            .compaction_runtime
            .accepted_manual_tools
            .iter()
            .find_map(|(key, accepted)| {
                (accepted.request.is_ui_request()
                    && accepted.request.target_agent_id.as_str() == target)
                    .then(|| key.clone())
            })
    }

    /// Start an accepted request outside the committed activation scheduler.
    pub(super) fn start_accepted_manual_compaction(
        &mut self,
        target_cid: &AgentId,
        request_key: &ManualCompactionRequestKey,
    ) -> bool {
        let plan = self.plan_manual_boundary(
            target_cid,
            request_key,
            self.selected_activation_watermark(target_cid),
        );
        !matches!(
            self.apply_manual_boundary(target_cid, plan),
            BoundaryOutcome::Ordinary
                | BoundaryOutcome::NoRequest
                | BoundaryOutcome::TerminalCommitted
        )
    }

    /// Has a previous decision taken custody of this request through
    /// publication?
    fn manual_fact_in_flight(
        &self,
        target_cid: &AgentId,
        request_key: &ManualCompactionRequestKey,
    ) -> bool {
        // Rechecks can race interception or a retained append retry.
        // The existing publication owner, not another plan, must settle it.
        let owns_request = |event: &Event| match event {
            Event::AgentManualCompactionRequestFailed(failed) => {
                request_key.belongs_to(&failed.target_agent_id)
                    && &failed.request_id == request_key.request_id()
            }
            Event::AgentStandaloneCompactionStarted(started) => {
                request_key.belongs_to(&started.agent_id)
                    && matches!(&started.trigger,
                        tau_proto::StandaloneCompactionTrigger::ManualUi { request_id }
                        | tau_proto::StandaloneCompactionTrigger::ManualAgentTool { request_id, .. }
                        if request_id == request_key.request_id())
            }
            _ => false,
        };
        self.pending_boundary_event(target_cid, owns_request)
    }

    /// A late grant cannot start a new episode ahead of an already planned UI
    /// start. Unlike a rejected request terminal, that start takes over the
    /// activation and releases the grant when it commits.
    pub(super) fn ui_compaction_start_pending(&self, cid: &AgentId) -> bool {
        let Some(key) = self.queued_ui_request(cid) else {
            return false;
        };
        let is_start = |event: &Event| {
            matches!(event,
            Event::AgentStandaloneCompactionStarted(started)
                if key.belongs_to(&started.agent_id)
                    && matches!(&started.trigger,
                        tau_proto::StandaloneCompactionTrigger::ManualUi { request_id }
                        if request_id == key.request_id()))
        };
        self.prompt_coordination
            .compaction_runtime
            .rejected_ui_boundary_facts
            .get(cid)
            .is_some_and(is_start)
            || self.pending_boundary_event(cid, is_start)
    }

    fn pending_boundary_event(
        &self,
        target_cid: &AgentId,
        owns_request: impl Fn(&Event) -> bool,
    ) -> bool {
        self.runtime_io
            .publication
            .pending_intercept
            .as_ref()
            .is_some_and(|pending| owns_request(&pending.event))
            || self
                .runtime_io
                .publication
                .deferred
                .iter()
                .any(|pending| owns_request(pending.event()))
            || matches!(
                self.prompt_coordination.prompt_runtime.pending_publish_completions.get(target_cid),
                Some(RetainedAgentPublish {
                    completion: AgentPublishCompletion::OwedCompactionFact { .. },
                    publication: Some(publication),
                }) if owns_request(&publication.approved_event)
            )
    }

    /// Do not fold new input into a capacity retry while an exact manual
    /// boundary fact owns the branch. Its admission will release or claim it.
    pub(super) fn manual_fact_blocks_capacity_retry(&self, cid: &AgentId) -> bool {
        self.prompt_coordination
            .compaction_runtime
            .rejected_ui_boundary_facts
            .contains_key(cid)
            || self
                .queued_ui_request(cid)
                .is_some_and(|key| self.manual_fact_in_flight(cid, &key))
    }

    /// Resolve blockers, model validity and branch eligibility without side
    /// effects.
    fn plan_manual_boundary(
        &self,
        target_cid: &AgentId,
        request_key: &ManualCompactionRequestKey,
        owner: Option<tau_proto::AgentHead>,
    ) -> ManualBoundaryPlan {
        let request_id = request_key.request_id();
        if self
            .prompt_coordination
            .compaction_runtime
            .rejected_ui_boundary_facts
            .contains_key(target_cid)
            || self.manual_fact_in_flight(target_cid, request_key)
        {
            return ManualBoundaryPlan::Blocked(BoundaryBlocker::RetainedPublication);
        }
        let Some(accepted) = self
            .prompt_coordination
            .compaction_runtime
            .accepted_manual_tools
            .get(request_key)
        else {
            return ManualBoundaryPlan::NoRequest;
        };
        let reject = |reason| ManualBoundaryPlan::Reject {
            ui: accepted.request.is_ui_request(),
            failed: tau_proto::AgentManualCompactionRequestFailed {
                request_id: request_id.clone(),
                target_agent_id: accepted.request.target_agent_id.clone(),
                reason,
            },
        };
        if accepted.awaiting_restore_discovery {
            // Keep the intent ahead of ordinary activation until model
            // selection is authoritative.
            return ManualBoundaryPlan::Blocked(BoundaryBlocker::ProviderDiscovery);
        }
        let Some(target) = self.agent_runtime.agent_registry.agents.get(target_cid) else {
            return reject(tau_proto::ManualCompactionRequestFailureReason::TargetUnloaded);
        };
        // A provider-closed transcript prefix does not settle the outstanding
        // checkpoint. Its committed restart terminal supplies the activation
        // that this request must carry through compaction.
        if accepted.request.is_ui_request()
            && matches!(&target.dispatch.activation_dispatch,
                ActivationDispatchState::DispatchUncertain { agent_prompt_id, .. }
                    if self.has_interrupted_inference_terminal(target_cid, agent_prompt_id))
        {
            return ManualBoundaryPlan::Blocked(BoundaryBlocker::InterruptedInference);
        }
        let target_tree = self
            .session_runtime
            .agent_store
            .agent(accepted.request.target_agent_id.as_str());
        if let Some(predecessor) = accepted
            .request
            .ui_source()
            .and_then(|ui| ui.eligible_automatic_transaction_id.as_ref())
            && target_tree
                .is_some_and(|tree| !tree.manual_ui_compaction_may_follow_automatic(predecessor))
        {
            // The automatic terminal either satisfies the intent or releases
            // it.
            return ManualBoundaryPlan::Blocked(BoundaryBlocker::AutomaticPredecessor);
        }
        let current_model = self.model_for_agent_role(target);
        if current_model.as_ref() != Some(&accepted.request.model) {
            return reject(tau_proto::ManualCompactionRequestFailureReason::ModelChanged);
        }
        if !self
            .provider_runtime
            .model_info
            .get(&accepted.request.model)
            .is_some_and(tau_proto::ProviderModelInfo::supports_explicit_standalone_compaction)
        {
            return reject(tau_proto::ManualCompactionRequestFailureReason::Unsupported);
        }
        if !self
            .provider_runtime
            .model_routes
            .contains_key(&accepted.request.model)
        {
            return reject(tau_proto::ManualCompactionRequestFailureReason::RouteFailed);
        }
        let current_head = target
            .identity
            .head
            .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node);
        let ui_request = accepted.request.is_ui_request();
        let ui_resume_inference = ui_request
            && (owner.is_some()
                || self.has_initial_provider_preparation(target_cid)
                || !matches!(target.turn.turn_state, AgentTurnState::Idle)
                || !target.dispatch.pending_prompts.is_empty());
        let blocked_recovery = self
            .matching_durable_failed_recovery(
                accepted.request.target_agent_id.as_str(),
                &accepted.request.model,
                current_head,
            )
            .map(|failed| {
                (
                    failed.transaction_id.clone(),
                    failed.cut,
                    failed.resume_through,
                )
            });
        let normalized_blocked_cut =
            blocked_recovery
                .as_ref()
                .and_then(|(_, failed_cut, resume)| {
                    self.normalized_blocked_recovery_cut(
                        accepted.request.target_agent_id.as_str(),
                        *failed_cut,
                        *resume,
                        current_head,
                    )
                });
        let safe_boundary = target_tree.is_some_and(|tree| {
            if blocked_recovery.is_some() && normalized_blocked_cut.is_none() {
                return false;
            }
            if ui_request {
                tree.contains_head_ancestry(accepted.request.requested_target_head, current_head)
                    && (blocked_recovery.is_some()
                        || tree.closed_provider_prefix_at_or_before(current_head) == current_head)
                    && tree.matches_ui_compaction_generation(accepted.request.target_generation)
            } else if accepted.request.required_tool_source().resume_inference {
                tree.contains_head_ancestry(accepted.request.requested_target_head, current_head)
                    && tree.has_complete_tool_round_for(
                        current_head.as_option(),
                        &accepted
                            .request
                            .required_tool_source()
                            .initiating_tool_call_id,
                    )
            } else if blocked_recovery.is_some() {
                tree.contains_head_ancestry(accepted.request.requested_target_head, current_head)
            } else {
                current_head == accepted.request.requested_target_head
            }
        });
        if !safe_boundary {
            return reject(tau_proto::ManualCompactionRequestFailureReason::StaleBranch);
        }
        let initial_cut = self.closed_provider_prefix_for_agent(
            accepted.request.target_agent_id.as_str(),
            current_head,
        );
        let wants_resume = ui_resume_inference
            || accepted
                .request
                .tool_source()
                .is_some_and(|source| source.resume_inference);
        let (cut, resume_through, supersedes) = blocked_recovery.map_or_else(
            || (initial_cut, wants_resume.then_some(current_head), None),
            |(failed_id, _, resume)| {
                (
                    normalized_blocked_cut.expect("safe blocked recovery has a normalized cut"),
                    (resume.is_some() || wants_resume).then_some(current_head),
                    Some(failed_id),
                )
            },
        );
        let target_public_id = accepted.request.target_agent_id.clone();
        let next_prompt_index = target.dispatch.next_prompt_index;
        let originator = target.identity.originator.clone();
        let transaction_id =
            tau_proto::CompactionTransactionId::parse(format!("ct-{next_prompt_index}"))
                .expect("generated transaction id");
        let compact_prompt_id =
            tau_proto::AgentPromptId::parse(format!("ap-{target_public_id}-{next_prompt_index}"))
                .expect("known-safe AgentPromptId must be valid");
        let trigger = if ui_request {
            tau_proto::StandaloneCompactionTrigger::ManualUi {
                request_id: request_id.clone(),
            }
        } else {
            tau_proto::StandaloneCompactionTrigger::ManualAgentTool {
                request_id: request_id.clone(),
                caller_agent_id: accepted
                    .request
                    .required_tool_source()
                    .caller_agent_id
                    .clone(),
                initiating_tool_call_id: accepted
                    .request
                    .required_tool_source()
                    .initiating_tool_call_id
                    .clone(),
            }
        };
        let started = Box::new(tau_proto::AgentStandaloneCompactionStarted {
            compact_prompt_id,
            operation: tau_proto::PromptOperation::StandaloneCompaction,
            agent_id: target_public_id,
            transaction_id,
            cut,
            resume_through,
            model: accepted.request.model.clone(),
            originator,
            supersedes,
            trigger,
        });
        ManualBoundaryPlan::Start {
            started,
            parent: current_head,
        }
    }

    fn apply_manual_boundary(
        &mut self,
        cid: &AgentId,
        plan: ManualBoundaryPlan,
    ) -> BoundaryOutcome {
        match plan {
            ManualBoundaryPlan::NoRequest => BoundaryOutcome::NoRequest,
            ManualBoundaryPlan::Blocked(reason) => BoundaryOutcome::Blocked(reason),
            ManualBoundaryPlan::Reject { failed, ui } => {
                let key = ManualCompactionRequestKey::new(
                    failed.target_agent_id.clone(),
                    failed.request_id.clone(),
                );
                let event = Event::AgentManualCompactionRequestFailed(failed);
                if ui {
                    self.publish_for_agent(cid, event);
                } else {
                    let parent = self
                        .selected_head_for_agent(cid)
                        .unwrap_or(tau_proto::AgentHead::Root);
                    self.publish_owed_compaction_fact(cid, parent, event);
                }
                if self
                    .prompt_coordination
                    .compaction_runtime
                    .accepted_manual_tools
                    .contains_key(&key)
                {
                    BoundaryOutcome::TerminalPending
                } else {
                    BoundaryOutcome::TerminalCommitted
                }
            }
            ManualBoundaryPlan::Start { started, parent } => {
                let target = self
                    .agent_runtime
                    .agent_registry
                    .agents
                    .get_mut(cid)
                    .expect("planned start has a loaded target");
                target.dispatch.next_prompt_index =
                    target.dispatch.next_prompt_index.saturating_add(1);
                let ui = matches!(
                    started.trigger,
                    tau_proto::StandaloneCompactionTrigger::ManualUi { .. }
                );
                let event = Event::AgentStandaloneCompactionStarted(*started);
                if ui {
                    self.publish_for_agent(cid, event);
                } else {
                    self.publish_owed_compaction_fact(cid, parent, event);
                }
                BoundaryOutcome::StartSubmitted
            }
        }
    }

    /// Inserts one automatic standalone compaction boundary before inference
    /// when the last accepted context usage reaches the role/model threshold.
    #[cfg(test)]
    pub(crate) fn schedule_standalone_auto_compaction(&mut self, cid: &AgentId) -> bool {
        self.schedule_standalone_auto_compaction_for_activation(cid, false)
    }

    /// Schedule compaction while preserving any already committed activation.
    #[cfg(test)]
    pub(super) fn schedule_standalone_auto_compaction_for_activation(
        &mut self,
        cid: &AgentId,
        committed_activation: bool,
    ) -> bool {
        let owner = committed_activation
            .then(|| self.selected_head_for_agent(cid))
            .flatten();
        !matches!(
            self.arbitrate_inference_boundary(cid, owner),
            BoundaryOutcome::Ordinary
                | BoundaryOutcome::NoRequest
                | BoundaryOutcome::TerminalCommitted
        )
    }

    /// Choose a protected predecessor, queued manual request or ordinary
    /// preflight, in that order, for a selected provider-closed boundary.
    pub(super) fn arbitrate_inference_boundary(
        &mut self,
        cid: &AgentId,
        owner: Option<tau_proto::AgentHead>,
    ) -> BoundaryOutcome {
        self.run_provider_closed_boundary(cid, BoundaryIntent::Dispatch, owner)
    }

    fn run_provider_closed_boundary(
        &mut self,
        cid: &AgentId,
        intent: BoundaryIntent,
        owner: Option<tau_proto::AgentHead>,
    ) -> BoundaryOutcome {
        let owed = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| agent.identity.agent_id.as_deref())
            .and_then(|agent_id| self.session_runtime.agent_store.agent(agent_id))
            .and_then(tau_core::AgentTree::standalone_compaction_recovery);
        let automatic = match owed {
            Some(tau_core::StandaloneCompactionRecovery::AwaitingAutomaticStart {
                decision,
                cut,
                finish_committed,
            }) => Some((decision, cut, finish_committed)),
            _ => None,
        };
        match BoundaryChoice::choose(intent, owner, automatic, self.queued_ui_request(cid)) {
            BoundaryChoice::NoWork => BoundaryOutcome::NoRequest,
            BoundaryChoice::WaitForAutomatic => {
                BoundaryOutcome::Blocked(BoundaryBlocker::AutomaticPredecessor)
            }
            BoundaryChoice::StartAutomatic(decision, cut) => {
                self.start_eager_automatic_compaction(cid, decision, cut);
                BoundaryOutcome::StartSubmitted
            }
            BoundaryChoice::Manual(key, owner) => {
                let plan = self.plan_manual_boundary(cid, &key, owner);
                self.apply_manual_boundary(cid, plan)
            }
            BoundaryChoice::Ordinary(_) => {
                if self.schedule_before_inference_compaction(cid) {
                    BoundaryOutcome::StartSubmitted
                } else {
                    BoundaryOutcome::Ordinary
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
