//! Central ingress, event delivery, and diagnostic I/O ownership.

use super::*;

/// Runtime I/O state with deliberate field order for shutdown and drop.
pub(crate) struct RuntimeIoState {
    /// Private configured-extension socket graph.
    pub(super) sockets: sockets::Broker,
    /// Lazy, live-only operator alert fanout for a registered session.
    pub(crate) ui_alerts: Option<crate::ui_alert::UiAlertPublisher>,
    /// Ephemeral agent-scoped exec workers.
    pub(crate) codemode: crate::codemode::Runtime,
    /// Lazy bounded worker for the independent shared blob storage domain.
    pub(crate) blobs: Option<crate::blob_worker::BlobWorker>,
    /// Only live configured harnesses hold a cross-host sharing lease.
    pub(crate) sharing: Option<crate::sharing::Lease>,
    /// Immutable startup projection, independent of later shell
    /// reconfiguration.
    pub(crate) blob_socket: Option<PathBuf>,
    /// Sender side of the central harness event channel.
    pub(crate) tx: Sender<HarnessEvent>,
    /// Receiver side of the central harness event channel.
    pub(crate) rx: Receiver<HarnessEvent>,
    /// Producer side of the bounded component-ingress lane.
    pub(crate) component_ingress_tx: ComponentIngressSender,
    /// Harness-owned component-ingress slot, closed before producer joins.
    pub(crate) component_ingress: ComponentIngress,
    /// Event held while overdue-deadline catch-up completes.
    pub(crate) pending_runtime_event: Option<HarnessEvent>,
    /// A release marker already queued behind admitted ingress.
    pub(crate) turn_floor_release: Option<Instant>,
    /// Monotonic idle clock for the opt-in daemon shutdown policy.
    pub(crate) idle_session: IdleSession,
    /// Best-effort cache maintenance, independent of shutdown.
    pub(super) transcripts: idle_transcript::Sweep,
    /// Independent inactivity authority for durable delegate retirement.
    pub(super) delegates: idle_delegate::Schedule,
    /// Deterministic post-receive clock cut for scheduler tests.
    #[cfg(test)]
    pub(crate) runtime_event_receive_cut: Option<Instant>,
    /// Live connection event bus and cursor owner.
    pub(crate) bus: EventBus,
    /// Runtime event sequencer.
    pub(crate) event_log: std::sync::Arc<EventLog>,
    /// Harness notices replayed to late UI clients.
    pub(crate) replayable_harness_notices: Vec<tau_proto::HarnessNotice>,
    /// Supervised extension connections that already emitted their sole
    /// minor-skew warning.
    pub(crate) protocol_version_skew_warned: HashSet<tau_proto::ConnectionId>,
    /// Last diagnostic warning about a lagging live follower.
    pub(crate) last_live_egress_lag_warning: Option<Instant>,
    /// Whether an emitted lag warning still awaits a global below-threshold
    /// notice.
    pub(crate) live_egress_lag_warning_active: bool,
    /// Producer for the best-effort debug event log.
    pub(crate) debug_log: Option<DebugEventLog>,
    /// Test-visible synchronous debug writer rollback poison.
    pub(crate) debug_log_poisoned: bool,
    /// Private process-local timing for accepted provider terminals.
    pub(crate) provider_terminal_timing: super::provider_terminal_timing::ProviderTerminalTiming,
    /// Interception, deferred publication, and continuation state.
    pub(crate) publication: PublicationState,
}
