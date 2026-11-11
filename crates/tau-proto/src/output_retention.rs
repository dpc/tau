use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::ByteCount;

/// Omission from one producer-identified rendered UTF-8 output scope.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct OutputOmission {
    /// Exact omitted rendered UTF-8 bytes; absent when not measured.
    pub rendered_bytes_omitted: Option<ByteCount>,
}

/// Ephemeral local saved rendering, not a shared artifact-store identity.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SavedOutput {
    /// Local spool path; lifetime and access remain producer-owned.
    pub path: PathBuf,
    /// Exact retained rendered UTF-8 bytes, including record framing.
    pub retained_rendered_bytes: ByteCount,
    /// Whether the file contains the entire identified rendering.
    pub complete_rendering: bool,
}

/// Result of an attempted save, distinct from no attempt.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SavedArtifact {
    /// A readable local rendering was retained.
    Available(SavedOutput),
    /// Saving was attempted but failed or was unavailable.
    Unavailable,
}

/// Value-only omission and saved-output facts; performs no filesystem I/O.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct OutputRetention {
    /// Absent when the identified rendering was not omitted.
    pub omission: Option<OutputOmission>,
    /// Absent when no save was attempted, even if output was omitted.
    pub saved: Option<SavedArtifact>,
}
