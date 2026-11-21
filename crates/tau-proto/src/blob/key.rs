use super::identifier::blob_id;

blob_id!(
    BlobKey,
    "Fixed 96-bit BLAKE3 public blob identity: exactly 24 lowercase hex digits.\n\
     Parsing and serde of typed identity fields accept only the bare key. Tool and UI\n\
     input uses `BlobReference` to deserialize bare keys, plain URIs,\n\
     and Markdown autolinks; formatting never changes stored identity. Original\n\
     tool-call arguments separately retain supplied text for replay. Full\n\
     64-digit physical locators stay private to harness storage. See\n\
     `SPEC-shared-blobs` for the distributed identity/display contract.",
    valid_key
);

impl BlobKey {
    /// Constructs the canonical identity from a full lowercase BLAKE3 digest.
    pub fn from_digest(hex: &str) -> Result<Self, super::BlobError> {
        if hex.len() != 64
            || !hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(super::BlobError::Invalid);
        }
        Self::parse(&hex[..super::BLOB_DIGEST_HEX_LEN])
    }

    /// Returns the canonical fixed-width identity.
    #[must_use]
    pub fn canonical(&self) -> &str {
        self.as_str()
    }

    /// Checks the fixed 96-bit identity against a full digest.
    #[must_use]
    pub fn matches_digest(&self, hex: &str) -> bool {
        super::blob_digest(self)
            .is_some_and(|expected| hex.len() == 64 && hex.starts_with(expected))
    }
}

fn valid_key(text: &str) -> bool {
    super::blob_digest(text).is_some()
}
