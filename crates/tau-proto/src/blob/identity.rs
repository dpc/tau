use serde::{Deserialize, Serialize};

use super::{BlobError, hasher};

#[cfg(test)]
mod tests;

/// Maximum UTF-8 byte length of each immutable metadata field.
pub const BLOB_METADATA_BYTES: usize = 255;

/// Truncates producer metadata at a UTF-8 boundary before binding its identity.
pub fn bounded_blob_metadata(value: &str) -> String {
    let mut end = value.len().min(BLOB_METADATA_BYTES);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_owned()
}

/// Hash scheme and immutable metadata belonging to a blob.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "IdentityWire")]
pub enum BlobIdentity {
    /// Historical objects hash only the payload and carry no metadata.
    #[default]
    LegacyPayload,
    /// Historical identity that includes the payload length before the payload.
    MetadataV1 {
        /// Optional original basename, not filesystem path authority.
        filename: Option<String>,
        /// Optional declared media type, not content validation.
        mime_type: Option<String>,
    },
    /// Current identity that can be computed before the payload length is
    /// known.
    MetadataV2 {
        /// Optional original basename, not filesystem path authority.
        filename: Option<String>,
        /// Optional declared media type, not content validation.
        mime_type: Option<String>,
    },
}

/// Deserialization shape validated before metadata enters protocol or storage.
#[derive(Deserialize)]
enum IdentityWire {
    /// Historical payload-only hash.
    LegacyPayload,
    /// Version-one metadata fields.
    MetadataV1 {
        /// Optional original basename.
        filename: Option<String>,
        /// Optional media declaration.
        mime_type: Option<String>,
    },
    /// Version-two metadata fields.
    MetadataV2 {
        /// Optional original basename.
        filename: Option<String>,
        /// Optional media declaration.
        mime_type: Option<String>,
    },
}

impl TryFrom<IdentityWire> for BlobIdentity {
    type Error = &'static str;

    fn try_from(value: IdentityWire) -> Result<Self, Self::Error> {
        let identity = match value {
            IdentityWire::LegacyPayload => Self::LegacyPayload,
            IdentityWire::MetadataV1 {
                filename,
                mime_type,
            } => Self::MetadataV1 {
                filename,
                mime_type,
            },
            IdentityWire::MetadataV2 {
                filename,
                mime_type,
            } => Self::MetadataV2 {
                filename,
                mime_type,
            },
        };
        if !identity.is_bounded() {
            return Err("blob metadata exceeds bound");
        }
        Ok(identity)
    }
}

impl BlobIdentity {
    /// Selects the current scheme for a new blob without metadata.
    pub fn anonymous() -> Self {
        Self::MetadataV2 {
            filename: None,
            mime_type: None,
        }
    }

    /// Constructs bounded immutable metadata for a new blob.
    pub fn metadata(
        filename: Option<String>,
        mime_type: Option<String>,
    ) -> Result<Self, BlobError> {
        let identity = Self::MetadataV2 {
            filename,
            mime_type,
        };
        if !identity.is_bounded() {
            return Err(BlobError::Invalid);
        }
        Ok(identity)
    }

    /// Checks metadata bounds even for values constructed directly in Rust.
    pub fn is_bounded(&self) -> bool {
        metadata_is_bounded(self.filename(), self.mime_type())
    }

    /// Accepts only the current identity scheme and bounded metadata for new
    /// writes.
    pub fn is_valid_for_upload(&self) -> bool {
        matches!(self, Self::MetadataV2 { .. }) && self.is_bounded()
    }

    /// Returns the recorded basename, without granting path authority.
    pub fn filename(&self) -> Option<&str> {
        match self {
            Self::LegacyPayload => None,
            Self::MetadataV1 { filename, .. } | Self::MetadataV2 { filename, .. } => {
                filename.as_deref()
            }
        }
    }

    /// Returns the recorded media declaration, without validating content.
    pub fn mime_type(&self) -> Option<&str> {
        match self {
            Self::LegacyPayload => None,
            Self::MetadataV1 { mime_type, .. } | Self::MetadataV2 { mime_type, .. } => {
                mime_type.as_deref()
            }
        }
    }

    /// Starts verification for this scheme; only historical MetadataV1 uses
    /// `payload_size`.
    ///
    /// To compute a new key before the payload size is known, use
    /// [`super::BlobHasher`].
    pub fn hasher(&self, payload_size: u64) -> blake3::Hasher {
        match self {
            Self::LegacyPayload => blake3::Hasher::new(),
            Self::MetadataV1 { .. } => {
                hasher::seed_v1(self.filename(), self.mime_type(), payload_size)
            }
            Self::MetadataV2 { .. } => hasher::seed_current(self.filename(), self.mime_type()),
        }
    }

    /// Hashes raw payload bytes using this identity's shared framing.
    pub fn digest(&self, bytes: &[u8]) -> blake3::Hash {
        let mut hasher = self.hasher(bytes.len() as u64);
        hasher.update(bytes);
        hasher.finalize()
    }
}

/// Checks the UTF-8 byte bound of both optional metadata fields.
pub(super) fn metadata_is_bounded(filename: Option<&str>, mime_type: Option<&str>) -> bool {
    [filename, mime_type]
        .into_iter()
        .flatten()
        .all(|field| field.len() <= BLOB_METADATA_BYTES)
}
