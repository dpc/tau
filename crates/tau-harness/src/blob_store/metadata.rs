use serde::{Deserialize, Serialize};

use super::*;

/// Maximum size of each private object record in either encoding.
const LIMIT: u64 = 4096;

/// Canonical age metadata is replaced atomically; original bytes never change.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Metadata {
    /// Closed schema version; unknown versions are preserved, not guessed.
    pub(super) version: u32,
    /// Exact original byte length.
    pub(super) size: u64,
    /// Last successful new explicit upload, monotonic across clock rollback.
    pub(super) last_put_at: u64,
    /// Immutable identity, explicit even for payload-only objects.
    pub(super) identity: tau_proto::BlobIdentity,
}

impl Metadata {
    /// Checks the closed storage schema and its corresponding identity scheme.
    pub(super) fn valid(&self) -> bool {
        self.version == 0 && self.identity.is_bounded() && self.size <= tau_proto::BLOB_MAX_BYTES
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

    /// Resolve the preferred record without silently repairing corrupt
    /// metadata.
    pub(super) fn read(directory: &Path, access: Access) -> Result<Self, BlobError> {
        Self::read_checked(directory, access, None)
    }

    /// Check the upload or retained descriptor before replacing any JSON.
    pub(super) fn preflight(
        directory: &Path,
        descriptor: &BlobDescriptor,
    ) -> Result<Option<Self>, BlobError> {
        if !transcript_roots::path_present(directory)? {
            return Ok(None);
        }
        Self::read_checked(directory, Access::Exclusive, Some(descriptor)).map(Some)
    }

    fn read_checked(
        directory: &Path,
        access: Access,
        expected: Option<&BlobDescriptor>,
    ) -> Result<Self, BlobError> {
        transcript_roots::require_directory(directory)?;
        read_record(
            &directory.join("meta.cbor"),
            LIMIT,
            access,
            Self::legacy,
            |metadata| {
                metadata.valid()
                    && expected.is_none_or(|descriptor| {
                        metadata.size == descriptor.size.get()
                            && metadata.identity == descriptor.identity
                    })
            },
        )
    }

    /// Write fresh staging metadata, or renew an existing record.
    pub(super) fn publish(&self, directory: &Path) -> Result<(), BlobError> {
        replace_record(&directory.join("meta.cbor"), self, LIMIT)
    }

    /// Check the legacy identity/version pair before normalizing the version.
    fn legacy(bytes: &[u8]) -> Result<Self, BlobError> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Legacy {
            version: u32,
            size: u64,
            last_put_at: u64,
            #[serde(default)]
            identity: tau_proto::BlobIdentity,
        }
        // Derived struct deserialization also accepts positional arrays.
        let first = bytes
            .iter()
            .copied()
            .find(|byte| !matches!(byte, b' ' | b'\t' | b'\r' | b'\n'));
        if first != Some(b'{') {
            return Err(BlobError::Integrity);
        }
        let old: Legacy = serde_json::from_slice(bytes).map_err(|_| BlobError::Integrity)?;
        let expected = match old.identity {
            tau_proto::BlobIdentity::LegacyPayload => 1,
            tau_proto::BlobIdentity::MetadataV1 { .. } => 2,
            tau_proto::BlobIdentity::MetadataV2 { .. } => 3,
        };
        if old.version != expected {
            return Err(BlobError::Integrity);
        }
        Ok(Self {
            version: 0,
            size: old.size,
            last_put_at: old.last_put_at,
            identity: old.identity,
        })
    }
}
