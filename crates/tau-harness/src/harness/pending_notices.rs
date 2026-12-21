//! Pending model-visible notices owned by the harness.
//!
//! These notices are state-machine edges that cannot be published immediately:
//! they must be folded into the next real user prompt so the model sees them in
//! context without an extra standalone turn.

use std::collections::{HashMap, HashSet};

use tau_proto::{AgentId, SessionId};

/// Model-visible notice state that is deliberately held until the next real
/// user prompt can fold it into context.
#[derive(Debug, Default)]
pub(crate) struct PendingPromptNoticeState {
    /// Resumed sessions that still need a one-shot internal restore notice
    /// folded immediately before the next real user prompt, with the last
    /// durable event timestamp seen before resume when available.
    pub(crate) restore_sessions: HashMap<SessionId, Option<tau_proto::UnixMicros>>,
    /// Per-background-tool restore notes that should be folded immediately
    /// before the owning agent's next real user prompt, not dispatched as
    /// standalone turns.
    pub(crate) restore_background_notices: HashMap<(SessionId, AgentId), Vec<String>>,
    /// Existing agents newly loaded into another session that still need a
    /// one-shot warning about session-scoped tool and extension state.
    pub(crate) changed_session_agents: HashSet<(SessionId, AgentId)>,
}
