//! One volatile opportunity, never a durable obligation.

use std::time::Instant;

/// Finish-time authority to recheck an idle policy on the same context.
#[derive(Debug)]
pub(crate) struct IdleCompaction {
    /// Anchor for all matching policies, including late deadline delivery.
    pub(crate) finished: Instant,
    /// Earliest eligible policy deadline.
    pub(crate) deadline: Instant,
    /// Active branch at finish.
    pub(crate) head: tau_proto::AgentHead,
    /// Exact model that supplied the input observation.
    pub(crate) model: tau_proto::ModelId,
    /// Ordinary prompt that supplied the input observation.
    pub(crate) prompt: tau_proto::AgentPromptId,
    /// Logical phase of the completed turn.
    pub(crate) status: tau_proto::AgentWorkStatusPhase,
}
