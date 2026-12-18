//! Owns publication interception and deferred commit continuations.
//!
//! Publication preserves one serial enqueue, intercept, commit, and post-commit
//! pipeline. Each committed disconnect terminal settles its own turn. The
//! scheduler drain waits for the entire disconnected connection's batch.

use super::*;

/// Runtime state for the harness publication pipeline.
///
/// The event log remains outside this state because it owns durable sequencing,
/// while this state owns only transient work surrounding each commit.
#[derive(Default)]
pub(crate) struct PublicationState {
    /// Source inherited by synchronous successors of a committed event/report.
    pub(crate) derived_source: Option<ConnectionId>,
    /// Event emission interceptors, exact name first and prefix fallback.
    pub(crate) interceptors: InterceptorRegistry,
    /// Interceptor connections awaiting one stale uncorrelated reply.
    pub(crate) suspended_interceptor_connections: HashSet<tau_proto::ConnectionId>,
    /// Currently in-flight interception.
    pub(crate) pending_intercept: Option<PendingIntercept>,
    /// Fatal error raised while a parked publish commits downstream.
    pub(crate) pending_error: Option<HarnessError>,
    /// Foreground terminals awaiting canonical commit after disconnect.
    pub(super) disconnect_terminals: DisconnectTerminals,
    /// Publishes deferred behind the currently in-flight interception.
    pub(crate) deferred: VecDeque<DeferredPublish>,
    /// Publish-idle dispatch and committed activation obligations.
    pub(crate) idle_dispatches: VecDeque<interception::DeferredPromptDispatch>,
    /// Exact agents whose ordinary activation checkpoint was rejected by
    /// semantic capacity before canonical admission.
    pub(crate) capacity_rejected_activations:
        HashMap<AgentId, tau_proto::AgentInferenceDispatchStarted>,
    /// Compact startup terminals retained until ordinary publication capacity
    /// becomes available.
    pub(crate) retained_start_terminals:
        HashMap<tau_proto::StartOperationId, interception::RetainedStartTerminal>,
    /// Deterministic one-shot live-log admission rejection for startup tests.
    #[cfg(test)]
    pub(crate) reject_next_start_terminal_live_admission_for_test: bool,
}

/// One scheduler barrier per disconnected connection generation.
#[derive(Default)]
pub(super) struct DisconnectTerminals {
    /// A commit identifies its batch by call ID after routing has been cleared.
    owners: HashMap<ToolCallId, ConnectionId>,
    /// Pending members of each live barrier.
    batches: HashMap<ConnectionId, HashSet<ToolCallId>>,
}

impl DisconnectTerminals {
    /// Register once, even if disconnect cleanup runs again during publication.
    pub(super) fn register(&mut self, connection: &ConnectionId, call: &ToolCallId) {
        self.owners.entry(call.clone()).or_insert_with(|| {
            self.batches
                .entry(connection.clone())
                .or_default()
                .insert(call.clone());
            connection.clone()
        });
    }

    /// Check terminal ownership before removing live tool routing.
    pub(super) fn contains(&self, call: &ToolCallId) -> bool {
        self.owners.contains_key(call)
    }

    /// Check whether this disconnect must defer its scheduler drain.
    pub(super) fn pending_for(&self, connection: &ConnectionId) -> bool {
        self.batches.contains_key(connection)
    }

    /// Return whether this was the last member, or None for an unrelated call.
    pub(super) fn remove(&mut self, call: &ToolCallId) -> Option<bool> {
        let connection = self.owners.remove(call)?;
        let batch = self
            .batches
            .get_mut(&connection)
            .expect("registered disconnect batch");
        batch.remove(call);
        if !batch.is_empty() {
            return Some(false);
        }
        self.batches.remove(&connection);
        Some(true)
    }
}
