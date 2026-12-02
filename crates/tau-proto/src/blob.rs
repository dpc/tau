//! Directed immutable blob transfers, independent of journals and extension
//! data.

use serde::{Deserialize, Serialize};

mod descriptor;
mod error;
mod frame;
mod identifier;
mod identity;
mod key;
mod limits;
mod listing;
mod read_id;
mod reference;
mod request_id;
mod result;
mod size;
#[cfg(test)]
mod tests;
mod upload_id;
pub use descriptor::BlobDescriptor;
pub use error::BlobError;
pub use frame::blob_frame_fits;
pub use identity::{BLOB_METADATA_BYTES, BlobIdentity, bounded_blob_metadata};
pub use key::BlobKey;
pub use limits::BlobLimits;
pub use listing::{BLOB_LIST_LIMIT, BlobListEntry, BlobSignature, blob_prefix_valid};
pub use read_id::BlobReadId;
pub use reference::BlobReference;
pub use request_id::BlobRequestId;
pub use result::{BlobResult, BlobValue};
pub use size::BlobSize;
pub use upload_id::BlobUploadId;

/// Maximum original object size, independent of image preview limits.
pub const BLOB_MAX_BYTES: u64 = 512 * 1024 * 1024;
/// Maximum raw payload in either transfer direction.
pub const BLOB_CHUNK_BYTES: usize = 1024 * 1024;
/// Maximum complete encoded Blob request or response frame.
pub const BLOB_FRAME_BYTES: usize = 8 * 1024 * 1024;
/// URI scheme used by canonical model-visible blob references.
pub const BLOB_REFERENCE_SCHEME: &str = "tau-blob";

/// One correlated, exact-session request from a configured extension or an
/// authenticated exact-session UI (which also has store discovery authority).
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct BlobRequest {
    /// Caller-selected correlation, bounded to 128 ASCII identifier bytes.
    pub request_id: BlobRequestId,
    /// Session binding that must still be current at admission.
    pub expected_session_id: crate::SessionId,
    /// Transient transfer operation; never a journal event.
    pub op: BlobOp,
}

impl BlobRequest {
    /// Validates raw bounds before cloning, queueing, or filesystem access.
    #[must_use]
    pub fn is_bounded(&self) -> bool {
        if !blob_identifier(&self.request_id) {
            return false;
        }
        match &self.op {
            BlobOp::List { prefix, limit } => {
                blob_prefix_valid(prefix) && *limit > 0 && *limit <= BLOB_LIST_LIMIT
            }
            BlobOp::Available => true,
            BlobOp::Begin { identity, .. } => {
                identity.is_bounded() && matches!(identity, BlobIdentity::MetadataV1 { .. })
            }
            BlobOp::Write {
                upload,
                offset,
                bytes,
            } => {
                blob_identifier(upload)
                    && bytes.len() <= BLOB_CHUNK_BYTES
                    && offset
                        .checked_add(bytes.len() as u64)
                        .is_some_and(|end| end <= BLOB_MAX_BYTES)
            }
            BlobOp::Finalize { upload } | BlobOp::Abort { upload } => blob_identifier(upload),
            BlobOp::Stat { key } | BlobOp::Open { key, .. } => blob_digest(key).is_some(),
            BlobOp::Read {
                read,
                offset,
                length,
            } => {
                blob_identifier(read)
                    && *offset <= BLOB_MAX_BYTES
                    && *length > 0
                    && *length as usize <= BLOB_CHUNK_BYTES
            }
            BlobOp::Close { read } => blob_identifier(read),
        }
    }
}

/// Bounded blob operations; enumeration requires separate UI authority.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum BlobOp {
    /// UI-only advisory whole-store discovery, newest explicit puts first.
    List {
        /// Bare-key prefix, applied before ranking and limiting.
        prefix: String,
        /// Maximum entries requested, bounded by `BLOB_LIST_LIMIT`.
        limit: u8,
    },
    /// Check persistent store availability before an expensive producer effect.
    Available,
    /// Allocate a connection-owned upload; a new upload renews age on commit.
    Begin {
        /// Exact expected original size.
        size: BlobSize,
        /// Immutable metadata and hash scheme requested by the producer.
        identity: BlobIdentity,
    },
    /// Append the next chunk or retransmit identical already accepted bytes.
    Write {
        /// Transient upload identity, not a public read key.
        upload: BlobUploadId,
        /// Absolute byte offset in the original.
        offset: u64,
        /// Original bytes, never included in Debug projections.
        #[serde(with = "serde_bytes")]
        bytes: Vec<u8>,
    },
    /// Publish complete synced bytes; recognized retries do not renew age.
    Finalize {
        /// Upload identity; completed receipts survive reconnection and
        /// restart.
        upload: BlobUploadId,
    },
    /// Cancel unfinished staging without deleting any committed shared object.
    Abort {
        /// Upload identity owned by this configured instance and session.
        upload: BlobUploadId,
    },
    /// Inspect immutable metadata without renewing age or pinning retention.
    Stat {
        /// Direct content digest key.
        key: BlobKey,
    },
    /// Open a bounded read transfer; cleanup skips active transfers.
    Open {
        /// Request a distinct NotFound error only for confirmed catalog
        /// absence.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        report_missing: bool,
        /// Direct content digest key.
        key: BlobKey,
    },
    /// Read a bounded chunk from an open transfer without renewing age.
    Read {
        /// Connection-owned read identity.
        read: BlobReadId,
        /// Absolute original byte offset.
        offset: u64,
        /// Requested raw byte count, at most `BLOB_CHUNK_BYTES`.
        length: u32,
    },
    /// Release an open transfer early; natural expiry also releases it.
    Close {
        /// Connection-owned read identity.
        read: BlobReadId,
    },
}

// Deliberately opaque: neither original bytes nor lookup/transfer keys belong
// in logs.
impl std::fmt::Debug for BlobOp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BlobOp(<private>)")
    }
}
impl std::fmt::Debug for BlobRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BlobRequest(<private>)")
    }
}

/// Number of hexadecimal digits in the fixed 96-bit blob identity.
pub const BLOB_DIGEST_HEX_LEN: usize = 24;

/// Tool-input grammar shared with `BlobReference`, not strict wire serde.
///
/// Prefer a bare 24-lowercase-hex-digit key; plain URI and Markdown autolink
/// spellings are conveniences normalized to `BlobKey` at the boundary.
pub const BLOB_ARGUMENT_PATTERN: &str =
    "^(?:[0-9a-f]{24}|tau-blob:[0-9a-f]{24}|<tau-blob:[0-9a-f]{24}>)$";

/// Returns the validated fixed-width public blob identity.
#[must_use]
pub fn blob_digest(key: &str) -> Option<&str> {
    (key.len() == BLOB_DIGEST_HEX_LEN
        && key
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    .then_some(key)
}

/// Formats one internal content-address key as the canonical Markdown autolink
/// used when embedding references in Markdown/context, not structured tool
/// APIs.
#[must_use]
pub fn blob_reference(key: &BlobKey) -> String {
    format!("<{}>", blob_uri(key))
}

/// Formats a blob locator for plain-text UI surfaces without Markdown
/// markup.
#[must_use]
pub fn blob_uri(key: &BlobKey) -> String {
    format!("{BLOB_REFERENCE_SCHEME}:{}", key.canonical())
}

/// Normalizes a bare 24-lowercase-hex-digit key (preferred for arguments),
/// plain URI, or Markdown autolink into one public identity.
///
/// `BlobReference` uses this parser for tool argument deserialization.
/// This forgiving input boundary does not change `BlobKey`'s strict
/// bare-key serde for typed identity fields. Display uses `blob_uri` for UI
/// and `blob_reference` for model context; the identity does not retain a
/// presentation spelling. Original tool-call arguments still retain supplied
/// text for replay. See `SPEC-shared-blobs` and
/// `SPEC-tau-proto-provider-data`'s tool-call argument dual representation.
pub fn parse_blob_reference(text: &str) -> Result<BlobKey, BlobError> {
    let locator = text
        .strip_prefix('<')
        .and_then(|text| text.strip_suffix('>'))
        .filter(|text| text.starts_with(&format!("{BLOB_REFERENCE_SCHEME}:")))
        .unwrap_or(text);
    let key = locator
        .strip_prefix(&format!("{BLOB_REFERENCE_SCHEME}:"))
        .unwrap_or(locator);
    BlobKey::parse(key)
}

/// Checks bounded RPC and operation identifiers before path construction.
#[must_use]
pub fn blob_identifier(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}
