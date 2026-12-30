//! Directed, transient reads. No reply is a journal or a discovery fact.

use tau_proto::skill_catalog::{SkillRead, SkillReadReply};

use super::*;
use crate::discovery::SkillAddress;

/// One authorized operation's continuation, discarded on cancellation.
pub(crate) type ReadCompletion =
    Box<dyn FnOnce(&mut Harness, Result<tau_skills::LoadedSkillContent, String>) + Send>;

/// What the draining caller should do after inspecting this slot.
pub(super) enum QueuedSkillRead {
    NotNeeded,
    Pending,
    Rejected,
}

/// Reply authority lives only until timeout, disconnect, or completion.
struct PendingRead {
    tool: Option<(AgentId, ToolCallId)>,
    reservation: Option<(AgentId, tau_proto::ObservationId)>,
    owner: tau_proto::ConnectionId,
    request: SkillRead,
    deadline: Instant,
    complete: ReadCompletion,
}

/// Outstanding requests are bounded per owner and carry no retained file bytes.
#[derive(Default)]
pub(crate) struct SkillReads {
    next_id: u64,
    pending: HashMap<u64, PendingRead>,
}

impl SkillReads {
    pub(super) fn next_deadline(&self) -> Option<Instant> {
        self.pending.values().map(|pending| pending.deadline).min()
    }
}

impl Harness {
    /// Explicit invocation uses user-invocable policy, not model visibility.
    pub(super) fn user_skill_address(
        &self,
        agent: &tau_proto::AgentId,
        text: &str,
    ) -> Option<SkillAddress> {
        let (name, _) = user_skill_invocation::parse_user_skill_command(text)?;
        let skill = self
            .prompt_coordination
            .context_discovery
            .frozen_agents
            .get(agent)?
            .skills
            .get(name)?;
        match &skill.source {
            DiscoveredSkillSource::Catalog { address, .. } if skill.user_invocable => {
                address.clone()
            }
            _ => None,
        }
    }

    /// Keep the FIFO entry in place until the owner replies. Recall and cancel
    /// remove the queue entry itself and therefore revoke this continuation.
    pub(super) fn reserve_queued_skill(&mut self, cid: &AgentId, index: usize) -> QueuedSkillRead {
        let Some(agent) = self.agent_runtime.agent_registry.agents.get(cid) else {
            return QueuedSkillRead::NotNeeded;
        };
        let Some(prompt) = agent.dispatch.pending_prompts.get(index) else {
            return QueuedSkillRead::NotNeeded;
        };
        let Some(id) = agent.identity.agent_id.clone() else {
            return QueuedSkillRead::NotNeeded;
        };
        let Some(address) = prompt
            .expand_user_skill_on_dispatch
            .then(|| self.user_skill_address(&id, &prompt.text))
            .flatten()
        else {
            return QueuedSkillRead::NotNeeded;
        };
        if prompt.skill_read_reservation.is_some() {
            return QueuedSkillRead::Pending;
        }
        let text = prompt.text.clone();
        let revision = self.prompt_coordination.context_discovery.frozen_agents[&id].revision;
        let incarnation = agent.identity.runtime_incarnation;
        let prompt = &mut self
            .agent_runtime
            .agent_registry
            .agents
            .get_mut(cid)
            .expect("known agent")
            .dispatch
            .pending_prompts[index];
        let observation = tau_proto::ObservationId::random();
        prompt.skill_read_reservation = Some(observation);
        let read_cid = cid.clone();
        let requested = self.request_skill_read(
            None,
            Some((cid.clone(), observation)),
            address.clone(),
            Box::new(move |h, result| {
                let cid = read_cid;
                let Some(index) = h
                    .agent_runtime
                    .agent_registry
                    .agents
                    .get(&cid)
                    .filter(|agent| {
                        agent.identity.runtime_incarnation == incarnation
                            && !agent.dispatch.terminating
                    })
                    .and_then(|agent| {
                        agent.dispatch.pending_prompts.iter().position(|prompt| {
                            prompt.skill_read_reservation == Some(observation)
                                && prompt.expand_user_skill_on_dispatch
                                && prompt.text == text
                        })
                    })
                else {
                    return;
                };
                let valid = h.agent_context_ready_for(&cid)
                    && h.prompt_coordination
                        .context_discovery
                        .frozen_agents
                        .get(&id)
                        .is_some_and(|frozen| frozen.revision == revision)
                    && h.user_skill_address(&id, &text) == Some(address);
                let outcome = if valid {
                    let (name, args) = user_skill_invocation::parse_user_skill_command(&text)
                        .expect("reserved command");
                    let skill = h.prompt_coordination.context_discovery.frozen_agents[&id].skills
                        [name]
                        .clone();
                    h.format_explicit_skill(
                        name,
                        args,
                        &skill,
                        result.and_then(|content| content.prepare_for_invocation()),
                    )
                } else {
                    Err("skill selection changed while loading".into())
                };
                let queue = &mut h
                    .agent_runtime
                    .agent_registry
                    .agents
                    .get_mut(&cid)
                    .expect("checked agent")
                    .dispatch
                    .pending_prompts;
                match outcome {
                    Ok((text, spans)) => {
                        let prompt = &mut queue[index];
                        prompt.recall_text = Some(std::mem::replace(&mut prompt.text, text));
                        prompt.trusted_internal_spans = spans;
                        prompt.expand_user_skill_on_dispatch = false;
                        // Keep the slot's identity until removal: new
                        // admissions and ordinary coalescing must still respect
                        // its FIFO position.
                    }
                    Err(error) => {
                        let prompt = queue.remove(index).expect("checked reservation");
                        h.reject_removed_skill(
                            &cid,
                            index,
                            prompt,
                            tau_proto::AgentPromptFailureStage::Preprocessing,
                            &error,
                        );
                    }
                }
                h.resume_discovery_fold(&cid);
                h.resume_discovery_dispatches(&id);
                h.drain_publish_idle_dispatches();
                h.try_advance_queue();
            }),
        );
        match requested {
            Ok(()) => QueuedSkillRead::Pending,
            Err((_complete, error)) => {
                // No asynchronous owner was installed. Reject this exact
                // slot and let the current dispatch/fold loop select again.
                let prompt = self
                    .pop_runnable_prompt_at(cid, index)
                    .expect("selected skill remains queued");
                let (name, _) = user_skill_invocation::parse_user_skill_command(&prompt.text)
                    .expect("selected command");
                let message = self.report_explicit_skill_load_failure(name, error);
                self.reject_removed_skill(
                    cid,
                    index,
                    prompt,
                    tau_proto::AgentPromptFailureStage::Preprocessing,
                    &message,
                );
                QueuedSkillRead::Rejected
            }
        }
    }

    /// Reconcile exactly the removed queue slot before the next input can
    /// dispatch. Internal-only entries need not be visible to a terminal.
    pub(super) fn reject_removed_skill(
        &mut self,
        cid: &AgentId,
        index: usize,
        prompt: PendingPrompt,
        stage: tau_proto::AgentPromptFailureStage,
        error: &str,
    ) {
        let Some(agent) = self.agent_runtime.agent_registry.agents.get(cid) else {
            return;
        };
        let class_index = agent
            .dispatch
            .pending_prompts
            .iter()
            .take(index)
            .filter(|entry| entry.message_class == prompt.message_class)
            .count();
        self.reject_skill_at_class_index(cid, class_index, &prompt, stage, error);
    }

    pub(super) fn reject_skill_at_class_index(
        &mut self,
        cid: &AgentId,
        class_index: usize,
        prompt: &PendingPrompt,
        stage: tau_proto::AgentPromptFailureStage,
        error: &str,
    ) {
        if let Some(correlation) = prompt.initial_prompt_correlation.clone() {
            self.publish_initial_prompt_failed(correlation, stage, error);
            return;
        }
        let Some(agent_id) = self.target_agent_id_for_agent(cid) else {
            return;
        };
        self.publish_event(
            Some(harness_connection_id()),
            Event::AgentPromptRejected(tau_proto::AgentPromptRejected {
                class_index: Some(class_index),
                agent_id,
                message_class: prompt.message_class,
                message: error.to_owned(),
            }),
        );
    }

    /// A fold drains the queue as a unit. Resolve its eligible remote commands
    /// in queue order before letting the existing fold continuation drain it.
    pub(super) fn fold_skill_index(&self, cid: &AgentId) -> Option<usize> {
        let agent = self.agent_runtime.agent_registry.agents.get(cid)?;
        if matches!(
            agent.turn.output_length_continuation,
            path_crate_agent::OutputLengthContinuationState::Planned(_)
                | path_crate_agent::OutputLengthContinuationState::OwnerPending(_)
                | path_crate_agent::OutputLengthContinuationState::OwnerReady(_)
        ) {
            // These folds reserve a continuation marker, not ordinary inputs.
            return None;
        }
        let id = agent.identity.agent_id.as_ref()?;
        agent.dispatch.pending_prompts.iter().position(|prompt| {
            prompt.expand_user_skill_on_dispatch
                && self.user_skill_address(id, &prompt.text).is_some()
        })
    }

    /// Admit a read, returning its uncalled continuation if admission fails.
    pub(crate) fn request_skill_read(
        &mut self,
        tool: Option<(AgentId, ToolCallId)>,
        reservation: Option<(AgentId, tau_proto::ObservationId)>,
        address: SkillAddress,
        complete: ReadCompletion,
    ) -> Result<(), (ReadCompletion, &'static str)> {
        let pending = &mut self.prompt_coordination.context_discovery.skill_reads;
        if pending
            .pending
            .values()
            .filter(|read| read.owner == address.owner)
            .count()
            >= 8
        {
            return Err((complete, "skill owner is busy"));
        }
        pending.next_id = pending
            .next_id
            .checked_add(1)
            .expect("skill request counter exhausted");
        let request = SkillRead {
            request_id: pending.next_id,
            catalog: address.catalog,
            entry: address.entry,
        };
        let delivered = self
            .runtime_io
            .bus
            .send_to(
                &address.owner,
                None,
                HarnessOutputMessage::SkillRead(request),
            )
            .is_ok_and(|report| !report.delivered_to.is_empty());
        if !delivered {
            return Err((complete, "skill owner is unavailable"));
        }
        pending.pending.insert(
            request.request_id,
            PendingRead {
                tool,
                reservation,
                request,
                owner: address.owner,
                deadline: Instant::now() + Duration::from_secs(30),
                complete,
            },
        );
        Ok(())
    }

    pub(super) fn retire_prompt_reads(
        &mut self,
        cid: &AgentId,
        observation: Option<tau_proto::ObservationId>,
    ) {
        self.prompt_coordination
            .context_discovery
            .skill_reads
            .pending
            .retain(|_, read| {
                !read.reservation.as_ref().is_some_and(|(id, token)| {
                    id == cid && observation.is_none_or(|obs| obs == *token)
                })
            });
    }

    pub(super) fn retire_skill_tool(&mut self, call_id: &ToolCallId) -> Option<AgentId> {
        self.prompt_coordination
            .context_discovery
            .skill_reads
            .pending
            .extract_if(|_, read| read.tool.as_ref().is_some_and(|(_, id)| id == call_id))
            .find_map(|(_, read)| read.tool.map(|(agent, _)| agent))
    }

    pub(super) fn retire_agent_skill_reads(&mut self, cid: &AgentId) {
        self.retire_prompt_reads(cid, None);
        // Started exec children retain their runtime route and capacity charge
        // after VM teardown. Keep their completion until reply or expiry; the
        // revision check rejects delivery to an unloaded or replaced agent.
        let nested = &self.tool_routing.tool_runtime.exec_inner_calls;
        self.prompt_coordination
            .context_discovery
            .skill_reads
            .pending
            .retain(|_, read| {
                !read
                    .tool
                    .as_ref()
                    .is_some_and(|(agent, call)| agent == cid && !nested.contains_key(call))
            });
    }

    pub(super) fn finish_skill_read(
        &mut self,
        source: &tau_proto::ConnectionId,
        reply: SkillReadReply,
    ) {
        let reads = &mut self
            .prompt_coordination
            .context_discovery
            .skill_reads
            .pending;
        let id = reply.request.request_id;
        if !reads
            .get(&id)
            .is_some_and(|read| &read.owner == source && read.request == reply.request)
        {
            return;
        }
        let read = reads.remove(&id).expect("checked pending read");
        (read.complete)(
            self,
            reply
                .outcome
                .map(|prefix| (&prefix).into())
                .map_err(|error| format!("skill owner: {error:?}")),
        );
    }

    pub(super) fn expire_skill_reads(
        &mut self,
        owner: Option<&tau_proto::ConnectionId>,
        now: Instant,
    ) {
        let expired = self
            .prompt_coordination
            .context_discovery
            .skill_reads
            .pending
            .extract_if(|_, read| owner == Some(&read.owner) || read.deadline <= now)
            .map(|(_, read)| read.complete)
            .collect::<Vec<_>>();
        for complete in expired {
            complete(self, Err("skill owner unavailable or timed out".into()));
        }
    }
}
