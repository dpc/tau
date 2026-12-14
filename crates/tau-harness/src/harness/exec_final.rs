//! A successful foreground exec can offer its answer in place of the
//! post-tool inference. Only the committed final consumes that obligation.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use super::*;

/// Live-only custody follows the exact result, including admission retries.
#[derive(Clone)]
pub(crate) struct StagedFinish {
    /// Worker incarnation which supplied the answer.
    pub(super) vm: Arc<AtomicBool>,
    /// Checked text; never inferred from output or treated as control syntax.
    text: crate::codemode::FinishText,
    /// Frozen dispatch owner of this invocation.
    prompt: AgentPromptId,
    /// Lowest frozen eager-compaction threshold, if enabled.
    pub(super) threshold: Option<tau_proto::TokenCount>,
    /// Status availability before the call snapshot retires.
    pub(super) status_available: bool,
}

impl Harness {
    /// Attach the request only to a successful foreground terminal.
    pub(crate) fn finish_exec_with_request(
        &mut self,
        cid: &AgentId,
        result: ToolResult,
        text: crate::codemode::FinishText,
        vm: Arc<AtomicBool>,
    ) {
        let runtime = &self.prompt_coordination.prompt_runtime;
        let finish = runtime
            .tool_call_prompt(&result.call_id)
            .filter(|_| {
                !self
                    .tool_routing
                    .tool_runtime
                    .tool_turn
                    .background_selected(&result.call_id)
            })
            .map(|prompt| StagedFinish {
                vm,
                text,
                prompt: prompt.clone(),
                status_available: runtime.trailer_prompts.status.contains(prompt),
                threshold: runtime.exec_final_threshold.get(prompt).copied(),
            });
        self.publish_terminal_tool_result_inner(Some(cid), None, result, true, finish);
    }

    /// Match the committed aggregate before changing runtime ownership.
    pub(super) fn prepare_exec_final(
        &self,
        cid: &AgentId,
        call: &ToolCallId,
        request: &StagedFinish,
    ) -> Option<tau_proto::AgentExecFinal> {
        let agent = self.agent_runtime.agent_registry.agents.get(cid)?;
        let answer = tau_proto::AgentExecFinal {
            agent_id: agent.identity.agent_id.clone()?,
            agent_prompt_id: request.prompt.clone(),
            outer_turn_id: agent.turn.outer_turn.active_id()?.clone(),
            through: self.selected_head_for_agent(cid)?,
            call_id: call.clone(),
            text: request.text.as_str().to_owned(),
        };
        let tree = self
            .session_runtime
            .agent_store
            .agent(answer.agent_id.as_str())?;
        tree.can_accept_exec_final(&answer).then_some(answer)
    }

    /// A peer that cannot decode the sole answer still needs a provider
    /// terminal. Check all attached UIs, including clients joining mid-turn.
    fn all_uis_support(&self, supports: fn(tau_proto::ProtocolVersion) -> bool) -> bool {
        let bus = &self.runtime_io.bus;
        bus.connections()
            .iter()
            .filter(|peer| peer.kind == tau_proto::ClientKind::Ui)
            .all(|peer| bus.protocol_version(&peer.id).is_some_and(supports))
    }

    /// Only the ordinary foreground transcript can deliver user output.
    pub(crate) fn can_print_user(&self, cid: &AgentId, call: &ToolCallId) -> bool {
        let Some(agent) = self.agent_runtime.agent_registry.agents.get(cid) else {
            return false;
        };
        let Some(prompt) = self
            .prompt_coordination
            .prompt_runtime
            .tool_call_prompt(call)
        else {
            return false;
        };
        // A side agent can acquire user authority after issuing its call.
        // Require both the original dispatch and current branch to qualify.
        agent.identity.originator.is_user()
            && agent.identity.agent_id.as_deref()
                .and_then(|id| self.session_runtime.agent_store.agent(id))
                .and_then(|tree| tree.prompt_started(prompt))
                .is_some_and(|start| start.originator.is_user())
            && !agent.turn.lifecycle_notification_only_turn
            && !agent.dispatch.terminating
            && agent.dispatch.pending_cancel.is_none()
            && !self
                .tool_routing
                .tool_runtime
                .tool_turn
                .background_selected(call)
            && self.tool_terminal_has_open_durable_owner(cid, call)
            // Check attached UIs at settlement. Later subscribers, including
            // those joining during admission retry, read the frozen result
            // under the normal best-effort protocol skew policy.
            && self.all_uis_support(tau_proto::ProtocolVersion::supports_conversation_text)
    }

    /// A skipped request cannot supply a provider measurement. Use only the
    /// exact last real observation, never predicted growth from the result.
    fn exec_below_terminal_threshold(
        &self,
        cid: &AgentId,
        answer: &tau_proto::AgentExecFinal,
        threshold: tau_proto::TokenCount,
    ) -> bool {
        let Some(agent) = self.agent_runtime.agent_registry.agents.get(cid) else {
            return false;
        };
        let Some(model) = self.model_for_agent_role(agent) else {
            return false;
        };
        agent.execution.context_usage_prompt_id.as_ref() == Some(&answer.agent_prompt_id)
            && self
                .automatic_compaction_reported_input_tokens(cid, &model)
                .is_some_and(|tokens| tokens < threshold)
    }

    /// Recheck *after* interception and on every capacity retry. While a
    /// publication is parked the runtime still projects the closing call;
    /// cancellation, teardown or a newer turn can take ownership instead.
    pub(super) fn admit_exec_final(
        &mut self,
        answer: &tau_proto::AgentExecFinal,
        sync: Option<&ConversationHeadSync>,
    ) -> bool {
        let Some(sync) = sync else {
            return false;
        };
        let Some(AgentPublishCompletion::ExecFinal { vm, threshold, .. }) = sync.completion()
        else {
            return false;
        };
        let cid = &sync.cid;
        let Some(agent) = self.agent_runtime.agent_registry.agents.get(cid) else {
            return false;
        };
        if sync.session_generation != self.session_runtime.current_session_generation
            || agent.identity.agent_id.as_ref() != Some(&answer.agent_id)
            || agent.turn.outer_turn.active_id() != Some(&answer.outer_turn_id)
            || !matches!(&agent.turn.turn_state, AgentTurnState::ToolsRunning { remaining_calls }
                if remaining_calls.sole_remaining() == Some(&answer.call_id))
            || agent.dispatch.terminating
            || agent.dispatch.pending_cancel.is_some()
            || self.agent_shutdown_requested()
        {
            return false;
        }
        let status = &agent.turn.work_status;
        let challenge = !status.has_settled_report_in(agent.turn.outer_turn.active_id())
            && status.decide_final(true) == Some(path_crate_agent::FinalStatusDecision::Challenge);
        if !challenge
            && agent.identity.originator.is_user()
            && !agent.turn.lifecycle_notification_only_turn
            && !self.agent_has_other_work(cid, &answer.agent_id)
            && self.retained_wait_completion_call_ids(cid).next().is_none()
            && self
                .background_completion_call_ids_for_teardown(cid)
                .is_empty()
            && !self
                .prompt_coordination
                .compaction_runtime
                .accepted_manual_tools
                .values()
                .any(|accepted| accepted.request.target_agent_id == answer.agent_id)
            && self.runtime_io.codemode.ready_to_finish(cid, vm)
            && threshold.is_none_or(|n| self.exec_below_terminal_threshold(cid, answer, n))
            && self.all_uis_support(tau_proto::ProtocolVersion::supports_exec_final)
            && self.publish_chain_is_idle()
            && self.selected_head_for_agent(cid) == Some(answer.through)
            && self
                .session_runtime
                .agent_store
                .agent(answer.agent_id.as_str())
                .is_some_and(|tree| tree.can_accept_exec_final(answer))
        {
            return true;
        }
        self.maybe_complete_agent_turn_for(cid, answer.call_id.as_str());
        self.try_advance_queue();
        false
    }

    /// Only an accepted answer has visible terminal side effects.
    pub(super) fn complete_exec_final(
        &mut self,
        answer: &tau_proto::AgentExecFinal,
        status_available: bool,
    ) {
        let Some(cid) = self.runtime_agent_id_for_target_agent(Some(answer.agent_id.as_str()))
        else {
            return;
        };
        let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid) else {
            return;
        };
        agent.turn.terminal_status_was_available = status_available;
        agent.turn.terminal_notice_eligible = true;
        agent.turn.terminal_outer_turn_id = Some(answer.outer_turn_id.clone());
        if !agent
            .turn
            .work_status
            .has_settled_report_in(Some(&answer.outer_turn_id))
            && agent.turn.work_status.invalidate_working()
        {
            self.notify_work_status_transition(&cid);
        }
        self.notify_agent_watchers_about_response(&cid, answer.text.clone());
        self.record_assistant_loop_signature(&cid, Some(&answer.text));
        self.set_agent_turn_state(&cid, AgentTurnState::Idle);
        self.try_advance_queue();
    }
}
