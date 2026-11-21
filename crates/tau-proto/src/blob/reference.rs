use super::{BlobError, BlobKey, parse_blob_reference};

/// Blob tool/UI input normalized to one canonical identity.
///
/// Prefer a bare 24-digit lowercase hex key. Deserialization also accepts a
/// `tau-blob:KEY` URI or Markdown `<tau-blob:KEY>` autolink for
/// convenient copying. Serialization always emits the bare key. Use this type
/// in tool argument structs, and keep strict `BlobKey` fields in
/// wire/history DTOs.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "String", into = "BlobKey")]
pub struct BlobReference {
    /// Validated identity, independent of the supplied presentation spelling.
    key: BlobKey,
}

impl BlobReference {
    /// Normalizes a bare key, plain URI, or Markdown autolink.
    pub fn parse(text: &str) -> Result<Self, BlobError> {
        parse_blob_reference(text).map(Self::from)
    }

    /// Borrows the normalized identity for a transfer or explicit formatting.
    #[must_use]
    pub fn key(&self) -> &BlobKey {
        &self.key
    }

    /// Consumes the input wrapper to obtain its strict canonical identity.
    #[must_use]
    pub fn into_key(self) -> BlobKey {
        self.key
    }
}

impl TryFrom<String> for BlobReference {
    type Error = BlobError;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        Self::parse(&text)
    }
}

impl std::str::FromStr for BlobReference {
    type Err = BlobError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse(text)
    }
}

impl From<BlobKey> for BlobReference {
    fn from(key: BlobKey) -> Self {
        Self { key }
    }
}

impl From<BlobReference> for BlobKey {
    fn from(reference: BlobReference) -> Self {
        reference.into_key()
    }
}
