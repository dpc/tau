use serde::Serialize;

use super::identity::metadata_is_bounded;
use super::{BlobError, BlobKey};

/// Incrementally computes a canonical key for a new blob without needing its
/// size.
///
/// Length limits for a transfer are independent of hashing.
pub struct BlobHasher {
    /// Digest seeded with the current domain and immutable metadata.
    digest: blake3::Hasher,
}

impl BlobHasher {
    /// Starts a new blob hash, rejecting metadata beyond the UTF-8 byte bound.
    pub fn begin(filename: Option<&str>, mime_type: Option<&str>) -> Result<Self, BlobError> {
        if !metadata_is_bounded(filename, mime_type) {
            return Err(BlobError::Invalid);
        }
        Ok(Self {
            digest: seed_current(filename, mime_type),
        })
    }

    /// Adds the next raw payload chunk in order.
    pub fn update(&mut self, chunk: &[u8]) {
        self.digest.update(chunk);
    }

    /// Returns the canonical key after the final payload chunk.
    pub fn finish(self) -> BlobKey {
        BlobKey::from_digest(self.digest.finalize().to_hex().as_str())
            .expect("BLAKE3 always produces a valid full digest")
    }
}

/// V2 header, serialized in lexicographic order of the encoded CBOR keys.
///
/// For text keys, order by UTF-8 byte length, then by UTF-8 bytes. Omit absent
/// fields so adding an optional field does not change existing preimages.
#[derive(Serialize)]
struct V2Header<'a> {
    /// Optional media type declaration.
    #[serde(skip_serializing_if = "Option::is_none")]
    mime: Option<&'a str>,
    /// Optional original basename.
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
}

/// Seeds the current scheme used by both producers and the store.
pub(super) fn seed_current(filename: Option<&str>, mime_type: Option<&str>) -> blake3::Hasher {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"tau.artifact\0\x02");
    ciborium::into_writer(
        &V2Header {
            mime: mime_type,
            name: filename,
        },
        &mut hasher,
    )
    .expect("CBOR text fields can always be written to BLAKE3");
    hasher
}

/// Seeds the frozen V1 framing, including the payload length.
pub(super) fn seed_v1(
    filename: Option<&str>,
    mime_type: Option<&str>,
    payload_size: u64,
) -> blake3::Hasher {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"tau.artifact\0\x01");
    for field in [filename, mime_type] {
        match field {
            None => {
                hasher.update(&[0]);
            }
            Some(value) => {
                hasher.update(&[1]);
                hasher.update(&(value.len() as u64).to_be_bytes());
                hasher.update(value.as_bytes());
            }
        }
    }
    hasher.update(&payload_size.to_be_bytes());
    hasher
}
