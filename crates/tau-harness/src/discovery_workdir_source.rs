//! Retained inputs and correlation for one configured workdir discovery source.

use std::time::Instant;

/// One loaded agent's source-local binding and replaceable refresh owner.
#[derive(Clone)]
pub(crate) struct DiscoveryWorkdirSource {
    /// Next ordinary use that should reconcile this owner's project files.
    pub(crate) next_scan: Instant,
    /// The pending request is a soft reconciliation rather than a setter.
    pub(crate) full_refresh: bool,
    /// Canonical metadata namespace owned by this configured source.
    pub(crate) metadata_key: tau_proto::AgentMetadataKey,
    /// Latest source-local refresh and its eventual installed disposition.
    pub(crate) refresh: Option<tau_proto::DiscoveryRefreshOutcome>,
    /// Scan deadline, cleared on accepted reply or degraded fallback.
    pub(crate) deadline: Option<Instant>,
    /// A successful scan covers the committed cwd, even if a later soft
    /// reconciliation failed and left a diagnostic.
    pub(crate) binding_valid: bool,
    /// Current source degradation, retained until a successful replacement.
    pub(crate) error: Option<String>,
}
