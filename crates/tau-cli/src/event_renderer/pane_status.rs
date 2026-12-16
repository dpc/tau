//! Attachment-local projection of agent state onto the pane's OSC 7501 record.

use std::collections::HashMap;

use tau_cli_term::ProgramStatus;
use tau_proto::{
    AgentId, AgentPromptId, AgentPromptTerminationReason, AgentRuntimeState, AgentStatsUpdated,
    AgentWorkStatusPhase, CompactionTransactionId, Event, PromptOperation,
    StandaloneCompactionFailureReason,
};

use super::EventRenderer;

/// Pane projection reduced from complete stats and live attention/cancellation.
#[derive(Default)]
pub(super) struct PaneStatus {
    /// Whether exact-session catch-up has completed successfully.
    pub(super) ready: bool,
    /// Current runtime state of each agent, including unselected agents.
    agents: HashMap<AgentId, PaneAgentStatus>,
    /// A fresh completion belonging to the current selection only.
    pub(super) fresh_done: bool,
}

/// Current pane projection inputs for one agent.
struct PaneAgentStatus {
    /// Harness-owned foreground activity.
    runtime: AgentRuntimeState,
    /// Last reported semantic work phase.
    phase: AgentWorkStatusPhase,
    /// Prompt that owns a stop, even if its idle snapshot arrived first.
    prompt: Option<PanePrompt>,
    /// Whether this prompt's turn has returned to idle.
    settled: bool,
    /// Live signal associated with the current or most recently settled turn.
    signal: TurnSignal,
    /// A foreground tool was canceled and has not led to another inference.
    tool_canceled: bool,
}

impl Default for PaneAgentStatus {
    fn default() -> Self {
        Self {
            runtime: AgentRuntimeState::Idle,
            phase: AgentWorkStatusPhase::Unreported,
            prompt: None,
            settled: false,
            signal: TurnSignal::None,
            tool_canceled: false,
        }
    }
}

/// Exact prompt or standalone transaction that can own a cancellation.
struct PanePrompt {
    /// Prompt targeted by stop/termination traffic.
    id: AgentPromptId,
    /// Standalone compaction transaction, when this is a compaction prompt.
    compaction: Option<CompactionTransactionId>,
}

/// Live turn signals not represented in stats snapshots.
#[derive(Clone, Copy, Default)]
enum TurnSignal {
    /// No overriding signal.
    #[default]
    None,
    /// The agent explicitly asked for the user's attention.
    Attention,
    /// The harness canceled or preempted the turn.
    Canceled,
}

impl EventRenderer {
    /// Updates the pane's inputs before replacing the shared stats baseline.
    pub(super) fn observe_pane_stats(&mut self, updated: &AgentStatsUpdated, replay: bool) {
        let phase = updated.work_status.phase();
        let agent = self
            .pane_status
            .agents
            .entry(updated.agent_id.clone())
            .or_default();
        let new_turn = agent.runtime == AgentRuntimeState::Idle
            && updated.runtime_state == AgentRuntimeState::Running;
        if new_turn {
            agent.signal = TurnSignal::None;
            agent.tool_canceled = false;
            if agent.settled {
                agent.prompt = None;
            }
            agent.settled = false;
        } else if updated.runtime_state == AgentRuntimeState::Idle {
            if agent.runtime == AgentRuntimeState::Running {
                agent.settled = true;
            }
            if replay {
                agent.prompt = None;
            }
        }
        agent.runtime = updated.runtime_state;
        agent.phase = phase;
        if self.selection.current_agent_id.as_ref() != Some(&updated.agent_id) {
            return;
        }
        if new_turn || phase != AgentWorkStatusPhase::Done {
            self.pane_status.fresh_done = false;
        }
        if !replay
            && self.pane_status.ready
            && phase == AgentWorkStatusPhase::Done
            && self
                .watches
                .agent_stats
                .get(&updated.agent_id)
                .is_some_and(|previous| previous.work_status != updated.work_status)
        {
            self.pane_status.fresh_done = true;
        }
        if !replay {
            self.refresh_pane_status();
        }
    }

    /// Folds prompt ownership and live attention/cancellation controls.
    pub(super) fn observe_pane_event(&mut self, event: &Event, replay: bool) {
        if !replay || !self.pane_status.ready {
            match event {
                Event::AgentPromptStarted(started)
                    if self.session.current_session_id.as_ref() == Some(&started.session_id) =>
                {
                    self.record_pane_prompt(
                        &started.agent_id,
                        &started.agent_prompt_id,
                        started.operation,
                        None,
                    )
                }
                Event::AgentPromptCreated(created)
                    if self.session.current_session_id.as_ref() == Some(&created.session_id) =>
                {
                    self.record_pane_prompt(
                        &created.agent_id,
                        &created.agent_prompt_id,
                        created.operation,
                        None,
                    )
                }
                Event::AgentStandaloneCompactionStarted(started) => self.record_pane_prompt(
                    &started.agent_id,
                    &started.compact_prompt_id,
                    started.operation,
                    Some(&started.transaction_id),
                ),
                _ => {}
            }
        }
        if replay {
            return;
        }
        match event {
            Event::AgentAttentionRequested(request)
                if self.session.current_session_id.as_ref() == Some(&request.session_id) =>
            {
                self.mark_pane_signal(&request.agent_id, TurnSignal::Attention);
            }
            Event::UiCancelPrompt(cancel)
                if self.session.current_session_id.as_ref() == Some(&cancel.session_id) =>
            {
                if let (Some(id), Some(prompt_id)) =
                    (&cancel.target_agent_id, &cancel.agent_prompt_id)
                {
                    self.cancel_pane_prompt(id, |prompt| &prompt.id == prompt_id);
                }
            }
            Event::AgentPromptTerminated(terminated)
                if terminated.reason == AgentPromptTerminationReason::Canceled =>
            {
                self.cancel_pane_prompt(&terminated.agent_id, |prompt| {
                    prompt.id == terminated.agent_prompt_id
                });
            }
            Event::AgentStandaloneCompactionFailed(failed)
                if failed.reason == StandaloneCompactionFailureReason::Cancelled =>
            {
                self.cancel_pane_prompt(&failed.agent_id, |prompt| {
                    prompt.compaction.as_ref() == Some(&failed.transaction_id)
                });
            }
            Event::ToolCancelled(canceled) => {
                if let Some(id) =
                    self.tool_terminal_agent(&canceled.call_id, canceled.display.as_ref())
                    && let Some(agent) = self.pane_status.agents.get_mut(&id)
                    && agent.runtime == AgentRuntimeState::Running
                {
                    agent.tool_canceled = true;
                }
            }
            Event::AgentExecFinal(finalized) => {
                if let Some(agent) = self.pane_status.agents.get_mut(&finalized.agent_id) {
                    agent.tool_canceled = false;
                }
            }
            _ => {}
        }
    }

    /// Binds cancellation to the latest prompt, retiring any previous owner.
    fn record_pane_prompt(
        &mut self,
        id: &AgentId,
        prompt_id: &AgentPromptId,
        operation: PromptOperation,
        transaction: Option<&CompactionTransactionId>,
    ) {
        let agent = self.pane_status.agents.entry(id.clone()).or_default();
        // Materialization and retries report the prompt ID but not the
        // standalone transaction. Its typed start remains authoritative.
        let compaction = transaction.cloned().or_else(|| {
            if operation == PromptOperation::StandaloneCompaction && !agent.settled {
                agent
                    .prompt
                    .as_ref()
                    .and_then(|prompt| prompt.compaction.clone())
            } else {
                None
            }
        });
        if let Some(prompt) = &mut agent.prompt
            && &prompt.id == prompt_id
        {
            if let Some(compaction) = compaction {
                prompt.compaction = Some(compaction);
            }
            return;
        }
        agent.prompt = Some(PanePrompt {
            id: prompt_id.clone(),
            compaction,
        });
        agent.settled = false;
        agent.tool_canceled = false;
        if matches!(agent.signal, TurnSignal::Canceled) {
            agent.signal = TurnSignal::None;
        }
    }

    /// Accepts cancellation for the current or exact just-settled prompt.
    fn cancel_pane_prompt(&mut self, id: &AgentId, matches: impl FnOnce(&PanePrompt) -> bool) {
        if self
            .pane_status
            .agents
            .get(id)
            .and_then(|agent| agent.prompt.as_ref())
            .is_some_and(matches)
        {
            self.mark_pane_signal(id, TurnSignal::Canceled);
        }
    }

    /// Records a live turn signal and refreshes only its owning view.
    fn mark_pane_signal(&mut self, id: &AgentId, signal: TurnSignal) {
        let agent = self.pane_status.agents.entry(id.clone()).or_default();
        if !matches!(agent.signal, TurnSignal::Canceled) {
            agent.signal = signal;
        }
        if self.selection.current_agent_id.as_ref() == Some(id) {
            if matches!(signal, TurnSignal::Canceled) {
                self.pane_status.fresh_done = false;
            }
            self.refresh_pane_status();
        }
    }

    /// Discards a retired runtime without changing the transcript selection.
    pub(super) fn forget_pane_agent(&mut self, id: &AgentId) {
        self.pane_status.agents.remove(id);
        if self.selection.current_agent_id.as_ref() == Some(id) {
            self.pane_status.fresh_done = false;
            self.refresh_pane_status();
        }
    }

    /// Sends the selected agent's current record after successful catch-up.
    pub(super) fn refresh_pane_status(&self) {
        if !self.pane_status.ready {
            return;
        }
        let status = self
            .selection
            .current_agent_id
            .as_ref()
            .and_then(|id| self.pane_status.agents.get(id))
            .map_or(ProgramStatus::Idle, |agent| {
                if agent.runtime == AgentRuntimeState::Running {
                    return ProgramStatus::Working;
                }
                if matches!(agent.signal, TurnSignal::Canceled) || agent.tool_canceled {
                    return ProgramStatus::Idle;
                }
                match (agent.signal, agent.phase) {
                    (TurnSignal::Attention, _) | (_, AgentWorkStatusPhase::Blocked) => {
                        ProgramStatus::Blocked
                    }
                    (_, AgentWorkStatusPhase::Working | AgentWorkStatusPhase::Waiting) => {
                        ProgramStatus::Working
                    }
                    (_, AgentWorkStatusPhase::Done) if self.pane_status.fresh_done => {
                        ProgramStatus::Done
                    }
                    _ => ProgramStatus::Idle,
                }
            });
        self.resources
            .handle
            .terminal_handle()
            .set_program_status(status);
    }
}
