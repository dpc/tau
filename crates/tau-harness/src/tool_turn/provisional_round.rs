use std::time::Instant;

use tau_proto::ToolCallId;

/// Read-only snapshot of a native round that ordinary placeholders can close.
pub(crate) struct ProvisionalToolRound {
    /// Still-running calls whose native results remain replaceable until seal.
    pub(crate) calls: Vec<ToolCallId>,
    /// Latest minimum-foreground cut among all remaining calls.
    pub(crate) eligible_at: Instant,
    /// Earliest dispatch-anchored fallback among all remaining calls.
    pub(crate) fallback_at: Instant,
}
