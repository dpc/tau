//! Original-byte policy for one native clipboard export reservation.

/// Maximum original bytes admitted for a raw MIME or copied-file export.
///
/// Copied-file framing is additional and does not consume this budget. The
/// caller selects the policy; terminal and multiplexer limits are independent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClipboardExportLimit {
    /// Original-byte ceiling, excluding the count-one copied-file envelope.
    bytes: u64,
}

impl ClipboardExportLimit {
    /// Captures an original-byte ceiling; zero permits only empty originals.
    #[must_use]
    pub const fn new(bytes: u64) -> Self {
        Self { bytes }
    }

    /// Checks an owned original without conflating its size with wire framing.
    pub(crate) const fn allows(self, original_bytes: usize) -> bool {
        original_bytes as u64 <= self.bytes
    }
}

impl Default for ClipboardExportLimit {
    fn default() -> Self {
        Self::new(16 * 1024 * 1024)
    }
}
