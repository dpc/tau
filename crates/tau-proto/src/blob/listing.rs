use serde::{Deserialize, Serialize};

use super::BlobDescriptor;

/// Hard page bound for UI-only blob discovery.
pub const BLOB_LIST_LIMIT: u8 = 10;

/// Advisory metadata, not a retention pin or verified content description.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct BlobListEntry {
    /// Full insertion key and original byte size.
    pub descriptor: BlobDescriptor,
    /// Latest explicit put timestamp; reads do not refresh it.
    pub last_put_at: u64,
}

impl std::fmt::Debug for BlobListEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BlobListEntry(<private>)")
    }
}

/// Small closed vocabulary of inert header inferences.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlobSignature {
    /// PNG signature.
    Png,
    /// JPEG start marker.
    Jpeg,
    /// GIF version header.
    Gif,
    /// WebP RIFF container header.
    Webp,
    /// PDF header.
    Pdf,
}

impl BlobSignature {
    /// Returns the inferred media declaration, not a validity guarantee.
    #[must_use]
    pub fn mime(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Gif => "image/gif",
            Self::Webp => "image/webp",
            Self::Pdf => "application/pdf",
        }
    }
}

/// Accepts only prefixes of the canonical bare-key grammar.
#[must_use]
pub fn blob_prefix_valid(prefix: &str) -> bool {
    prefix.len() <= super::BLOB_DIGEST_HEX_LEN
        && prefix
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
