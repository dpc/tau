use std::time::Instant;

use tau_proto::BlobSize;

/// Connection-owned original bytes buffered until publication.
pub(super) struct Upload {
    /// Configured instance and exact session admitted for finalization.
    pub(super) owner: String,
    /// Connection generation permitted to continue this unfinished operation.
    pub(super) connection: String,
    /// Exact expected original length.
    pub(super) size: BlobSize,
    /// Immutable hash scheme and metadata admitted at Begin.
    pub(super) identity: tau_proto::BlobIdentity,
    /// Already accepted original bytes.
    pub(super) bytes: Vec<u8>,
    /// Non-renewable expiry.
    pub(super) expires: Instant,
}
