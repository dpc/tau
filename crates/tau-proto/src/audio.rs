//! Encoded audio for model input.

use crate::BlobDescriptor;

/// Descriptor of original encoded audio in shared storage.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AudioReference {
    /// Exact size, immutable identity and fetch authority.
    pub blob: BlobDescriptor,
}

impl std::fmt::Debug for AudioReference {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioReference")
            .field("bytes", &self.blob.size.get())
            .finish_non_exhaustive()
    }
}

/// Infer a Codex audio MIME type from the container signature. This does
/// not inspect tracks, codecs or duration; the provider decodes the file.
/// Use the bytes rather than a filename or caller-controlled MIME hint so
/// inline and resolved tool results need no separate format field.
pub fn audio_mime_type(bytes: &[u8]) -> Option<&'static str> {
    match bytes {
        b if matches!(b.get(..4)?, b"RIFF" | b"RF64" | b"BW64" | b"RIFX")
            && b.get(8..12) == Some(b"WAVE") =>
        {
            Some("audio/wav")
        }
        b if b.starts_with(b"OggS") => Some("audio/ogg"),
        b if b.starts_with(b"ID3") => Some("audio/mpeg"),
        // Untagged MPEG Layer III: frame sync, version 1, 2 or 2.5, layer III.
        [0xff, 0xfa | 0xfb | 0xf2 | 0xf3 | 0xe2 | 0xe3, ..] => Some("audio/mpeg"),
        // ISO BMFF is shared with still images; look for an MPEG-4 brand.
        [_, _, _, _, b'f', b't', b'y', b'p', brand @ ..]
            if matches!(
                brand.get(..4)?,
                b"M4A " | b"M4B " | b"mp41" | b"mp42" | b"dash"
            ) || brand.starts_with(b"iso") =>
        {
            Some("audio/mp4")
        }
        // WebM's EBML header includes its document type.
        b if b.starts_with(b"\x1a\x45\xdf\xa3") && has_webm_doctype(&b[..b.len().min(4096)]) => {
            Some("audio/webm")
        }
        _ => None,
    }
}

/// Look for EBML DocType (0x4282), skipping its variable-width size field.
fn has_webm_doctype(header: &[u8]) -> bool {
    header.windows(3).enumerate().any(|(i, tag)| {
        if !tag.starts_with(b"\x42\x82") || tag[2] == 0 {
            return false;
        }
        let start = i + 3 + tag[2].leading_zeros() as usize;
        header.get(start..start + 4) == Some(b"webm")
    })
}
