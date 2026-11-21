use serde::{Deserialize, Serialize};

use super::BlobSize;

/// Startup operational blob policy, bounded by the protocol object ceiling.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BlobLimits {
    /// Maximum complete stored original, including any directory-format header.
    pub stored_bytes: BlobSize,
    /// Maximum aggregate regular-file content extracted from a directory.
    pub expanded_bytes: BlobSize,
}

impl Default for BlobLimits {
    fn default() -> Self {
        let size = BlobSize::new(32 * 1024 * 1024).expect("default fits protocol ceiling");
        Self {
            stored_bytes: size,
            expanded_bytes: size,
        }
    }
}
