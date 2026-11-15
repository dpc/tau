//! Credential-free observation of profile identity replacement.

use serde::{Deserialize, Serialize};

use crate::ProviderName;

/// Provider-local profile change, independently observable during maintenance.
///
/// The harness invalidates only shared cooldown evidence for older epochs from
/// this exact provider connection. It never infers account identity from the
/// counter, and quota telemetry cannot produce this observation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProviderProfileEpochReport {
    /// Configured provider namespace.
    pub provider: ProviderName,
    /// Monotonically allocated connection-local epoch, unrelated to secrets.
    pub profile_epoch: u64,
}
