use serde::{Deserialize, Serialize};

use super::{BlobError, BlobIdentity, BlobKey, BlobSize};

/// Canonical identity, immutable metadata, and validated payload byte length.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobDescriptor {
    /// Validated original content digest.
    pub key: BlobKey,
    /// Validated original byte length.
    pub size: BlobSize,
    /// Missing historical fields retain payload-only verification.
    #[serde(default)]
    pub identity: BlobIdentity,
}

impl BlobDescriptor {
    /// Validates an original byte length while preserving the typed digest.
    pub fn new(key: BlobKey, size: u64) -> Result<Self, BlobError> {
        Ok(Self {
            key,
            size: BlobSize::new(size)?,
            identity: BlobIdentity::LegacyPayload,
        })
    }

    /// Builds a descriptor from complete bytes and a validated identity.
    pub fn from_bytes(bytes: &[u8], identity: BlobIdentity) -> Result<Self, BlobError> {
        if !identity.is_bounded() {
            return Err(BlobError::Invalid);
        }
        Ok(Self {
            key: BlobKey::from_digest(identity.digest(bytes).to_hex().as_str())?,
            size: BlobSize::new(bytes.len() as u64)?,
            identity,
        })
    }

    /// Verifies payload size and the complete metadata-bound identity.
    pub fn verify(&self, bytes: &[u8]) -> Result<(), BlobError> {
        if !self.identity.is_bounded()
            || self.size.get() != bytes.len() as u64
            || !self
                .key
                .matches_digest(self.identity.digest(bytes).to_hex().as_str())
        {
            return Err(BlobError::Integrity);
        }
        Ok(())
    }
}
