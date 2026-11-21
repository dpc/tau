use super::identifier::blob_id;

blob_id!(
    BlobRequestId,
    "Bounded caller-selected Blob RPC correlation, not an object key.",
    super::blob_identifier
);
