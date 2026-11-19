use serde::{Deserialize, Serialize};

use crate::{ArtifactKey, CompactionTransactionId};

/// Durable presentation metadata; publication never gates compaction or
/// inference.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentCompactionArchiveReady {
    /// Persistent agent that owns the archived boundary.
    pub agent_id: crate::AgentId,
    /// Transaction and ordinary shared-store key for the replaced prefix.
    pub artifact: CompactionRecallArtifact,
}

/// Observational locator for a standalone compaction's searchable transcript.
///
/// This does not pin the archive or grant compaction/recovery authority.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CompactionRecallArtifact {
    /// Accepted standalone transaction whose replaced prefix was archived.
    pub transaction_id: CompactionTransactionId,
    /// Shared-store archive identity, subject to ordinary artifact retention.
    pub key: ArtifactKey,
}
