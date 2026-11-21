use serde::{Deserialize, Serialize};

/// Canonical age metadata is replaced atomically; original bytes never change.
#[derive(Serialize, Deserialize)]
pub(super) struct Metadata {
    /// Closed schema version; unknown versions are preserved, not guessed.
    pub(super) version: u32,
    /// Exact original byte length.
    pub(super) size: u64,
    /// Last successful new explicit upload, monotonic across clock rollback.
    pub(super) last_put_at: u64,
    /// Historical metadata defaults to payload-only identity.
    #[serde(default)]
    pub(super) identity: tau_proto::BlobIdentity,
}

impl Metadata {
    /// Checks the closed storage schema and its corresponding identity scheme.
    pub(super) fn valid(&self) -> bool {
        matches!(
            (&self.identity, self.version),
            (tau_proto::BlobIdentity::LegacyPayload, 1)
                | (tau_proto::BlobIdentity::MetadataV1 { .. }, 2)
        ) && self.identity.is_bounded()
            && self.size <= tau_proto::BLOB_MAX_BYTES
    }

    /// Reconstructs the exact descriptor without discarding immutable metadata.
    pub(super) fn descriptor(
        &self,
        key: tau_proto::BlobKey,
    ) -> Result<tau_proto::BlobDescriptor, tau_proto::BlobError> {
        if !self.valid() {
            return Err(tau_proto::BlobError::Integrity);
        }
        let mut descriptor = tau_proto::BlobDescriptor::new(key, self.size)?;
        descriptor.identity = self.identity.clone();
        Ok(descriptor)
    }

    /// Preserves legacy receipt recovery while all new writes use version two.
    pub(super) fn version(identity: &tau_proto::BlobIdentity) -> u32 {
        match identity {
            tau_proto::BlobIdentity::LegacyPayload => 1,
            tau_proto::BlobIdentity::MetadataV1 { .. } => 2,
        }
    }
}
