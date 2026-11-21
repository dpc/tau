use super::identifier::blob_id;

blob_id!(
    BlobReadId,
    "Bounded connection-owned read transfer identity, not an object key.",
    super::blob_identifier
);
