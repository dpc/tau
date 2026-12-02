//! Bounded verified original-byte reads for shell, image, and attachment
//! consumers.

use tau_proto::{
    BLOB_CHUNK_BYTES, BlobDescriptor, BlobError, BlobKey, BlobOp, BlobReadId, BlobSize, BlobValue,
};

#[cfg(test)]
mod tests;

/// One pinned read; verification precedes access to the completed original
/// bytes.
pub struct BlobDownload {
    /// Consumer-specific allocation ceiling, checked before reading any chunks.
    max_bytes: BlobSize,
    /// Requested canonical content identity.
    key: BlobKey,
    /// Open transfer identity, owned by the current connection.
    read: Option<BlobReadId>,
    /// Immutable original descriptor returned by Open.
    descriptor: Option<BlobDescriptor>,
    /// Accepted bounded original ranges.
    bytes: Vec<u8>,
    /// Whether digest and exact original size have been verified.
    verified: bool,
    /// Whether Close acknowledged the end of the bounded read.
    closed: bool,
}

impl BlobDownload {
    /// Creates a download for an already validated digest key.
    #[must_use]
    pub fn new(key: BlobKey) -> Self {
        Self::with_max_bytes(key, BlobSize::new(16 * 1024 * 1024).expect("legacy limit"))
    }

    /// Creates a download with an explicit consumer byte budget. The ordinary
    /// constructor retains its 16 MiB limit for image and clipboard consumers.
    #[must_use]
    pub fn with_max_bytes(key: BlobKey, max_bytes: BlobSize) -> Self {
        Self {
            max_bytes,
            key,
            read: None,
            descriptor: None,
            bytes: Vec::new(),
            verified: false,
            closed: false,
        }
    }

    /// Returns the next request without advancing; read retries never renew
    /// age.
    #[must_use]
    pub fn next_op(&self) -> Option<BlobOp> {
        if self.closed {
            return None;
        }
        let Some(read) = &self.read else {
            return Some(BlobOp::Open {
                report_missing: true,
                key: self.key.clone(),
            });
        };
        if self.verified {
            return Some(BlobOp::Close { read: read.clone() });
        }
        Some(BlobOp::Read {
            read: read.clone(),
            offset: self.bytes.len() as u64,
            length: BLOB_CHUNK_BYTES as u32,
        })
    }

    /// Returns the immutable descriptor after the open response is accepted.
    #[must_use]
    pub fn descriptor(&self) -> Option<&BlobDescriptor> {
        self.descriptor.as_ref()
    }

    /// Accepts one correlated response and validates exact ranges and final
    /// digest.
    ///
    /// Callers enforce response correlation and encoded frame bounds first.
    pub fn accept(&mut self, value: BlobValue) -> Result<(), BlobError> {
        match (self.next_op(), value) {
            (Some(BlobOp::Open { .. }), BlobValue::Opened { read, descriptor }) => {
                if !tau_proto::blob_identifier(&read) {
                    return Err(BlobError::Invalid);
                }
                // Retain Close authority even when this consumer rejects the
                // descriptor; do not leave a valid server read pinned to
                // expiry.
                self.read = Some(read);
                if descriptor.key != self.key || descriptor.size.get() > self.max_bytes.get() {
                    return Err(BlobError::Invalid);
                }
                self.descriptor = Some(descriptor);
            }
            (
                Some(BlobOp::Read {
                    offset: expected, ..
                }),
                BlobValue::Chunk { offset, bytes, eof },
            ) => {
                let size = self
                    .descriptor
                    .as_ref()
                    .ok_or(BlobError::Invalid)?
                    .size
                    .get();
                let end = expected
                    .checked_add(bytes.len() as u64)
                    .ok_or(BlobError::Invalid)?;
                if offset != expected
                    || bytes.len() > BLOB_CHUNK_BYTES
                    || size < end
                    || eof != (end == size)
                    || (bytes.is_empty() && !eof)
                {
                    return Err(BlobError::Integrity);
                }
                self.bytes.extend_from_slice(&bytes);
                if eof {
                    self.descriptor
                        .as_ref()
                        .ok_or(BlobError::Integrity)?
                        .verify(&self.bytes)?;
                    self.verified = true;
                }
            }
            (Some(BlobOp::Close { .. }), BlobValue::Done) => self.closed = true,
            _ => return Err(BlobError::Invalid),
        }
        Ok(())
    }

    /// Supplies best-effort close on cancellation or verification failure.
    #[must_use]
    pub fn close_op(&self) -> Option<BlobOp> {
        self.read
            .as_ref()
            .map(|read| BlobOp::Close { read: read.clone() })
    }

    /// Returns verified original bytes only after releasing the read transfer.
    pub fn into_bytes(self) -> Result<Vec<u8>, BlobError> {
        if self.closed && self.verified {
            Ok(self.bytes)
        } else {
            Err(BlobError::Invalid)
        }
    }
}
