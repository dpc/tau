//! Private shell projection protocol. One stream owns at most one transfer;
//! requests and replies alternate, so neither correlation nor session IDs
//! cross the projection. A broken stream always retires its transfer.

use std::time::Duration;

use tau_proto::{BlobOp, BlobReadId, BlobUploadId, BlobValue};

/// Set by the projecting shell, consumed only by opted-in harnesses.
pub const ENV: &str = "TAU_FORWARDED_BLOB_SOCKET";

/// Maximum wait for the projecting shell to receive an upstream reply,
/// leaving room for delivery within the 15-second frame timeout.
pub const REPLY_TIMEOUT: Duration = Duration::from_secs(12);

/// Live capability held by both ends of one stream.
#[derive(Clone, PartialEq, Eq)]
pub enum Transfer {
    /// One unfinished put.
    Upload(BlobUploadId),
    /// One open reader.
    Read(BlobReadId),
}

impl Transfer {
    /// Identifies the transfer required to dispatch an operation.
    pub fn required(op: &BlobOp) -> Option<Self> {
        match op {
            BlobOp::Write { upload, .. }
            | BlobOp::Finalize { upload }
            | BlobOp::Abort { upload } => Some(Self::Upload(upload.clone())),
            BlobOp::Read { read, .. } | BlobOp::Close { read } => Some(Self::Read(read.clone())),
            BlobOp::List { .. }
            | BlobOp::Available
            | BlobOp::Begin { .. }
            | BlobOp::Stat { .. }
            | BlobOp::Open { .. } => None,
        }
    }

    /// Captures ownership before attempting to return the reply.
    pub fn granted(value: &BlobValue) -> Option<Self> {
        match value {
            BlobValue::Upload { upload } => Some(Self::Upload(upload.clone())),
            BlobValue::Opened { read, .. } => Some(Self::Read(read.clone())),
            _ => None,
        }
    }

    /// Returns the best-effort release operation for a disconnected client.
    pub fn release(self) -> BlobOp {
        match self {
            Self::Upload(upload) => BlobOp::Abort { upload },
            Self::Read(read) => BlobOp::Close { read },
        }
    }
}

#[cfg(unix)]
mod stream;
#[cfg(unix)]
pub use stream::Stream;
