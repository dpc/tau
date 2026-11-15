//! Single-use transfer from content-free admission to a materialized request.

use serde::{Deserialize, Serialize};

use crate::AgentPromptCreated;

/// Harness grant of the exact prepared finite attempt.
///
/// Providers consume the admission token before starting work and reject token,
/// model, operation, or prompt-identity mismatches without remote execution.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProviderAttemptExecute {
    /// Ready admission token from the same provider connection incarnation.
    pub admission_id: String,
    /// Freshly materialized request, never retained across logical retries.
    pub prompt: AgentPromptCreated,
}
