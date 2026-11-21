use serde::{Deserialize, Serialize};

use super::{BlobDescriptor, BlobError, BlobReadId, BlobRequestId, BlobUploadId};

/// One directed correlated transfer response.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct BlobResult {
    /// Exact request correlation.
    pub request_id: BlobRequestId,
    /// Success value or fixed error classification.
    pub result: Result<BlobValue, BlobError>,
}

/// Successful transfer values.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "value", rename_all = "snake_case")]
pub enum BlobValue {
    /// Complete advisory top-N page from a UI-only query.
    Listed {
        /// Bounded entries in descending put time, then ascending full-key
        /// order.
        entries: Vec<super::BlobListEntry>,
    },
    /// Availability, cancellation, or close acknowledged.
    Done,
    /// A newly admitted upload.
    Upload {
        /// Transient upload identity.
        upload: BlobUploadId,
    },
    /// Next accepted write offset.
    Written {
        /// End of all currently accepted bytes.
        next_offset: u64,
    },
    /// Finalized or inspected original identity.
    Descriptor(BlobDescriptor),
    /// Opened original with a bounded read lifetime.
    Opened {
        /// Transient read identity.
        read: BlobReadId,
        /// Immutable identity to verify after transfer.
        descriptor: BlobDescriptor,
    },
    /// Original byte range from an open transfer.
    Chunk {
        /// Requested absolute offset.
        offset: u64,
        /// Original bytes; omitted from Debug.
        #[serde(with = "serde_bytes")]
        bytes: Vec<u8>,
        /// Whether this range reaches the original end.
        eof: bool,
    },
}

impl std::fmt::Debug for BlobValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BlobValue(<private>)")
    }
}
impl std::fmt::Debug for BlobResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BlobResult(<private>)")
    }
}
