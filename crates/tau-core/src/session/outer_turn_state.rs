use std::collections::HashMap;

use tau_proto::{AgentOuterTurnId, NodeId};

/// Replay-derived state for outer turns and foreground exec answers.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct OuterTurnState {
    /// Durable outer turns keyed by stable identity and their session/terminal
    /// state.
    pub(super) by_id: HashMap<AgentOuterTurnId, OuterTurnFold>,
    /// Sole currently open durable outer turn.
    pub(super) active: Option<AgentOuterTurnId>,
    /// Latest successful foreground exec aggregate. ToolResultItem itself
    /// intentionally erases the distinction between final and placeholder.
    pub(super) foreground_exec_result: Option<NodeId>,
    /// The open turn has committed an exec answer and owes only its finish.
    pub(super) exec_final_finish_owed: Option<AgentOuterTurnId>,
}

/// Folded durable state for one outer turn.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct OuterTurnFold {
    /// First journal occurrence after the initial activation cut, if any.
    pub(super) activation: Option<NodeId>,
    /// Session attributed by the immutable start.
    pub(super) session_id: tau_proto::SessionId,
    /// Whether a matching terminal fact was observed.
    pub(super) finished: bool,
    /// Harness runtime that authored the start.
    pub(super) runtime_id: tau_proto::AccountingRuntimeId,
    /// Initial inference prompt that opened the turn.
    pub(super) agent_prompt_id: tau_proto::AgentPromptId,
}
