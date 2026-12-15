//! Restricted PCM WAV for model input. Metadata never leaves the reader.

use crate::BlobDescriptor;

/// Descriptor of a prepared, metadata-free PCM WAV in shared storage.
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

/// Borrowed, validated 16-bit PCM sample frames and their fixed WAV format.
pub struct PcmWav<'a> {
    /// The standard sixteen-byte PCM format block.
    format: &'a [u8],
    /// Complete interleaved sample frames.
    samples: &'a [u8],
    /// Validated playback byte rate.
    rate: u32,
}

impl<'a> PcmWav<'a> {
    /// Reject compressed, ambiguous, oversized, truncated and sub-25ms clips.
    /// Bounds on source size and sample rate also bound playback below nine
    /// minutes.
    pub fn parse(bytes: &'a [u8]) -> Option<Self> {
        if bytes.len() > 8 * 1024 * 1024
            || !bytes.starts_with(b"RIFF")
            || le32(bytes.get(4..8)?) as usize != bytes.len() - 8
            || bytes.get(8..12)? != b"WAVE"
        {
            return None;
        }
        let mut chunks = &bytes[12..];
        let (mut format, mut samples) = (None, None);
        // Bound metadata traversal independently of the encoded-byte budget.
        for _ in 0..1024 {
            if chunks.is_empty() {
                break;
            }
            let header = chunks.get(..8)?;
            let size = le32(&header[4..]) as usize;
            let payload = chunks[8..].get(..size)?;
            chunks = &chunks[8..][size..];
            chunks = chunks.get(size % 2..)?;
            match &header[..4] {
                b"fmt " if format.is_none() => {
                    // WAVEFORMATEX can append an explicit zero cbSize to PCM.
                    format = Some(match payload {
                        [pcm @ .., 0, 0] if pcm.len() == 16 => pcm,
                        pcm if pcm.len() == 16 => pcm,
                        _ => return None,
                    });
                }
                b"data" if samples.is_none() && format.is_some() => samples = Some(payload),
                b"fmt " | b"data" => return None,
                _ => {}
            }
        }
        let (format, samples) = (format?, samples?);
        let channels = u16::from_le_bytes([format[2], format[3]]);
        let hz = le32(&format[4..8]);
        if !chunks.is_empty()
            || format[..2] != [1, 0]
            || !(1..=2).contains(&channels)
            || !(8_000..=48_000).contains(&hz)
            || format[14..] != [16, 0]
        {
            return None;
        }
        let frame = channels * 2;
        let rate = hz * u32::from(frame);
        if le32(&format[8..12]) != rate
            || format[12..14] != frame.to_le_bytes()
            || !samples.len().is_multiple_of(usize::from(frame))
            || samples.len() * 40 < rate as usize
        {
            return None;
        }
        Some(Self {
            format,
            samples,
            rate,
        })
    }

    /// Returns the clip duration in whole milliseconds.
    pub fn duration_ms(&self) -> u64 {
        self.samples.len() as u64 * 1000 / u64::from(self.rate)
    }

    /// Only the canonical 44-byte header and sample frames can be retained.
    pub fn is_canonical(bytes: &'a [u8]) -> bool {
        Self::parse(bytes).is_some_and(|wav| wav.samples.len() + 44 == bytes.len())
    }

    /// Encodes only the standard format and data chunks, dropping ancillary
    /// data.
    pub fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(44 + self.samples.len());
        let len = self.samples.len() as u32;
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + len).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16_u32.to_le_bytes());
        bytes.extend_from_slice(self.format);
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&len.to_le_bytes());
        bytes.extend_from_slice(self.samples);
        bytes
    }
}

/// Called only for exact-width fields within checked slices.
fn le32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes.try_into().expect("four-byte field"))
}
