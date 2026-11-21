use serde::{Deserialize, Serialize};

/// Validated original byte count, independent of decoded media allocations.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "u64", into = "u64")]
pub struct BlobSize(
    /// Original length at or below the supported object bound.
    u64,
);

impl BlobSize {
    /// Validates the supported original object bound.
    pub fn new(size: u64) -> Result<Self, super::BlobError> {
        if super::BLOB_MAX_BYTES < size {
            return Err(super::BlobError::Invalid);
        }
        Ok(Self(size))
    }

    /// Returns the validated raw byte count for filesystem/transport APIs.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

impl TryFrom<u64> for BlobSize {
    type Error = super::BlobError;
    fn try_from(size: u64) -> Result<Self, Self::Error> {
        Self::new(size)
    }
}

impl From<BlobSize> for u64 {
    fn from(size: BlobSize) -> Self {
        size.get()
    }
}
