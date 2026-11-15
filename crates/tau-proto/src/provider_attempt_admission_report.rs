//! Provider observations at credential and worker-capacity admission
//! boundaries.

use serde::{Deserialize, Serialize};

use crate::ProviderName;

/// Exact-source observation for one content-free preparation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProviderAttemptAdmissionReport {
    /// Echo of the harness's fresh preparation correlation.
    pub admission_id: String,
    /// Configured provider namespace whose profile was resolved.
    pub provider: ProviderName,
    /// Opaque provider-local profile epoch, scoped to its connection
    /// incarnation.
    ///
    /// This is a monotonically allocated counter, not a credential/account
    /// hash.
    pub profile_epoch: u64,
    /// Credential preparation or single-use execution readiness.
    pub stage: ProviderAttemptAdmissionStage,
}

/// Distinct admission boundaries needed by queued first attempts and probes.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderAttemptAdmissionStage {
    /// Credentials and episode pins are resolved, but no capacity is reserved.
    ///
    /// The harness captures a manual probe's cooldown generation here.
    Prepared,
    /// One finite worker slot is reserved until execute, release, or shutdown.
    ///
    /// The admission ID is the single-use grant token. No inference has run.
    Ready,
}
