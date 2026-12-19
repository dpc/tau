//! Recovery for a fully materialized provider delivery rejected before send.
use super::*;

/// A duplicated optional hint must never trigger context recovery. Strip it
/// from both live projections and measure the actual envelope again before
/// the first send, preserving all other input and the same admission grant.
pub(super) fn check_provider_delivery(
    frame: &mut HarnessOutputMessage,
    event: &mut Event,
) -> Result<(), tau_proto::EncodeError> {
    let result = check_protocol_message_size(frame);
    if matches!(&result, Err(tau_proto::EncodeError::Io(e)) if e.kind() == io::ErrorKind::FileTooLarge)
        && let Event::AgentPromptCreated(observer) = event
        && observer.response_schema.is_some()
        && let HarnessOutputMessage::Deliver(delivery) = frame
    {
        let prompt = match delivery.event.as_mut() {
            Event::AgentPromptCreated(prompt) => prompt,
            Event::AgentProviderAttemptExecuteRequested(execute) => &mut execute.prompt,
            _ => return result,
        };
        prompt.response_schema = None;
        observer.response_schema = None;
        return check_protocol_message_size(frame);
    }
    result
}

/// Measure only effective request input, excluding the identities created for
/// every dispatch. Hash directly into bounded memory on the rare failure path.
fn input_digest(prompt: &AgentPromptCreated) -> Option<[u8; 32]> {
    let mut digest = blake3::Hasher::new();
    tau_proto::encode_message(
        &mut digest,
        &(
            &prompt.system_prompt,
            &prompt.context,
            &prompt.tools,
            &prompt.tools_ref,
            &prompt.hosted_tools,
            &prompt.model,
            &prompt.model_params,
            &prompt.tool_choice,
            &prompt.compaction,
            &prompt.local_summary_continuation,
            &prompt.summary_time,
        ),
    )
    .ok()?;
    Some(*digest.finalize().as_bytes())
}

impl Harness {
    /// Claim only the live incarnation and committed rejection that queued the
    /// wake. Cold reconstruction already handles this same durable cut.
    pub(super) fn resume_local_capacity_retreat(
        &mut self,
        cid: &AgentId,
        incarnation: u64,
        prompt_id: &AgentPromptId,
    ) {
        let Some(agent) = self.agent_runtime.agent_registry.agents.get(cid) else {
            return;
        };
        if agent.identity.runtime_incarnation != incarnation
            || agent.dispatch.in_flight_prompt.as_ref() != Some(prompt_id)
            || agent.dispatch.pending_cancel.is_some()
        {
            return;
        }
        let recovery = agent
            .identity
            .agent_id
            .as_ref()
            .and_then(|id| self.session_runtime.agent_store.agent(id.as_str()))
            .and_then(tau_core::AgentTree::standalone_compaction_recovery);
        if let Some(tau_core::StandaloneCompactionRecovery::RejectedAwaitingFailure {
            response,
            ..
        }) = recovery
            && response.agent_prompt_id == *prompt_id
        {
            self.fail_standalone_compaction(
                cid,
                &response,
                tau_proto::StandaloneCompactionFailureReason::MessageTooLarge,
                None,
            );
        }
    }

    /// Consume the undelivered grant, refund dispatch accounting, and publish
    /// one normal recovery owner. Never send the stripped diagnostic probe.
    pub(super) fn reject_oversized_provider_delivery(
        &mut self,
        cid: &AgentId,
        authority: &PromptDispatchAuthority,
        frame: &mut HarnessOutputMessage,
    ) {
        let HarnessOutputMessage::Deliver(delivery) = frame else {
            unreachable!()
        };
        let prompt = match delivery.event.as_mut() {
            Event::AgentPromptCreated(prompt) => prompt,
            Event::AgentProviderAttemptExecuteRequested(execute) => &mut execute.prompt,
            _ => unreachable!(),
        };
        let standalone = prompt.operation == tau_proto::PromptOperation::StandaloneCompaction;
        let digest = (!standalone).then(|| input_digest(prompt)).flatten();
        prompt.context.blocks.clear();
        let fixed_fits = protocol_message_fits(frame);
        let started = &authority.started;
        let id = &started.agent_prompt_id;
        let preserved = self.failed_route_output_length_thinking(cid, id);
        let mut response = prompt_materialization::undelivered_response(
            id.clone(),
            started.agent_id.clone(),
            started.originator.clone(),
            format!(
                "encoded harness-to-provider delivery exceeds {} bytes; no model request was made; reduce the system prompt, tools, or context",
                tau_proto::MAX_SEMANTIC_MESSAGE_BYTES
            ),
            tau_proto::ProviderFailureKind::EncodedMessageTooLarge,
        );
        let completion = if standalone {
            Some(AgentPublishCompletion::StandaloneContextRejection {
                reducer: CommittedStandaloneContextRejection {
                    cancelled: false,
                    yield_before_retreat: true,
                    response: Box::new(response.clone()),
                    source: None,
                },
                owned_publication: None,
            })
        } else if fixed_fits
            && let Some(digest) = digest
            && let ProviderTerminalPlan::ReactiveContextRecovery(plan) =
                self.classify_reactive_context_recovery(cid, &response, None)
        {
            let tree = self
                .session_runtime
                .agent_store
                .agent(started.agent_id.as_str())
                .expect("durable checkpoint");
            if tree.preceding_compaction_grew(id) {
                response.recovery_disposition =
                    tau_proto::ContextRecoveryDisposition::CompactionGrowthStopped;
                response.error = Some("Compaction increased input size; automatic recovery stopped. Reduce the prompt or tools.".into());
                None
            } else if tree.repeats_oversized_delivery(id, digest) {
                response.error = Some("Compaction left the oversized provider input unchanged; no model request was made. Reduce the prompt or tools, rewind, or compact manually.".into());
                None
            } else {
                response.recovery_disposition =
                    tau_proto::ContextRecoveryDisposition::OversizedDeliveryCompactionPlanned(
                        digest,
                    );
                Some(AgentPublishCompletion::ReactiveContextRecovery {
                    reducer: CommittedReactiveContextRecovery {
                        checkpoint: plan.checkpoint,
                        source: None,
                    },
                    owned_publication: None,
                })
            }
        } else {
            None
        };
        if let Some(timing) = &authority.materialization_timing {
            timing.finish_failure();
        }
        self.remember_ephemeral_provider_prompt(id);
        self.dispose_undelivered_prompt(id, completion.is_some());
        if let Some(completion) = completion {
            self.publish_event_for_agent_with_completion(
                cid,
                None,
                Event::ProviderResponseFinished(response),
                Some(completion),
                false,
            );
        } else {
            if let Some(state) = preserved
                && let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid)
            {
                agent.turn.turn_state = state;
            }
            let message = response.error.clone().expect("local diagnostic");
            self.emit_harness_failure(&message);
            self.terminalize_undelivered_owned_dispatch(cid, message, Some(response));
        }
    }
}
