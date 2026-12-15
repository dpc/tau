//! Naming and conservative media inference for local blob file presentation.

use tau_cli_term::ClipboardFileName;
use tau_client::BlobMedia;

/// Keeps a safe recorded name or derives a suffix for the supplied fallback
/// stem.
pub(crate) fn file_name(
    identity: &tau_proto::BlobIdentity,
    media: &BlobMedia,
    fallback: impl FnOnce() -> String,
) -> Result<ClipboardFileName, &'static str> {
    let directory = identity.mime_type() == Some(tau_blob::DIRECTORY_MIME);
    let recorded = identity
        .filename()
        .filter(|name| ClipboardFileName::new((*name).to_owned()).is_ok());
    let name = match (recorded, directory) {
        (Some(name), false) => name.to_owned(),
        (Some(name), true) => tau_blob::directory_filename(name),
        (None, _) => {
            let suffix = if directory {
                "tar.zst"
            } else {
                file_extension(media, identity.mime_type())
            };
            format!("{}.{suffix}", fallback())
        }
    };
    ClipboardFileName::new(name)
}

/// Recognized binary signatures keep their suffix. A known media claim can
/// refine a plain-text or unknown-binary fallback, but does not change the
/// bytes.
fn file_extension(media: &BlobMedia, recorded_mime: Option<&str>) -> &'static str {
    let inferred = tau_blob::filename_extension(&media.mime);
    if !media.plain_alias
        && let Some(suffix) = inferred
    {
        return suffix;
    }
    recorded_mime
        .and_then(tau_blob::filename_extension)
        .or(inferred)
        .unwrap_or("bin")
}

/// Existing image/PDF and complete-buffer text inference plus a small set of
/// inert audio/video/archive signatures. No HTML/XML/SVG or executable
/// sniffing, decompression, container traversal, or body validation.
pub(crate) fn infer(bytes: &[u8]) -> Result<BlobMedia, &'static str> {
    if let Some(mime) = binary_mime(bytes) {
        return Ok(BlobMedia {
            mime: mime.to_owned(),
            plain_alias: false,
        });
    }
    BlobMedia::select(bytes, None)
}

/// Fixed header recognition; MP4 brand scanning is limited to a 512-byte ftyp
/// box. Patterns follow the WHATWG MIME Sniffing audio/video/archive tables,
/// without adopting browser active-content or permissive text sniffing.
fn binary_mime(bytes: &[u8]) -> Option<&'static str> {
    if tau_blob::is_zstd(bytes) {
        Some("application/zstd")
    } else if bytes.starts_with(b"PK\x03\x04") || bytes.starts_with(b"PK\x05\x06") {
        Some("application/zip")
    } else if bytes.starts_with(b"\x1f\x8b\x08") {
        Some("application/gzip")
    } else if bytes.starts_with(b"Rar!\x1a\x07\x00") || bytes.starts_with(b"Rar!\x1a\x07\x01\x00") {
        Some("application/vnd.rar")
    } else if bytes.starts_with(b"ID3")
        && matches!(bytes.get(3), Some(2..=4))
        && bytes.get(4).is_some_and(|revision| *revision != 0xff)
        && bytes
            .get(6..10)
            .is_some_and(|size| size.iter().all(|byte| *byte < 0x80))
    {
        Some("audio/mpeg")
    } else if bytes.starts_with(b"OggS\x00") {
        Some("application/ogg")
    } else if bytes.starts_with(b"RIFF") {
        match bytes.get(8..12) {
            Some(b"WAVE") => Some("audio/wav"),
            Some(b"AVI ") => Some("video/avi"),
            _ => None,
        }
    } else {
        mp4_mime(bytes)
    }
}

/// Recognizes MP4 brands, not every ISO-BMFF container (e.g. AVIF/HEIF).
fn mp4_mime(bytes: &[u8]) -> Option<&'static str> {
    let size = u32::from_be_bytes(bytes.get(..4)?.try_into().ok()?) as usize;
    if !(16..=512).contains(&size) || !size.is_multiple_of(4) || bytes.get(4..8)? != b"ftyp" {
        return None;
    }
    let brands = bytes.get(8..size)?;
    brands
        .as_chunks::<4>()
        .0
        .iter()
        .enumerate()
        .any(|(index, brand)| index != 1 && matches!(brand, b"mp41" | b"mp42"))
        .then_some("video/mp4")
}
