//! Cancellation of content-free admission without inventing a failed attempt.

use serde::{Deserialize, Serialize};

/// Releases queued preparation or unused ready capacity.
///
/// Unknown or already-consumed tokens are harmless. This operation never
/// cancels a granted backend attempt; ordinary prompt cancellation owns that.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProviderAttemptRelease {
    /// Exact connection-local admission token to retire.
    pub admission_id: String,
}
