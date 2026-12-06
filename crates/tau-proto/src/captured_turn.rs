use crate::ContextMessage;

/// One captured conversational turn and its ordered participant messages.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CapturedTurn {
    /// Original utterance displayed by peers that only understand ordinary
    /// Data.
    unsplit: ContextMessage,
    /// Successive parts, all with extension-data authority.
    parts: Vec<ContextMessage>,
}

impl CapturedTurn {
    /// Maximum number of parts from one capture.
    pub const MAX_PARTS: usize = 16;
    /// Maximum combined semantic bytes of the fallback and all parts.
    pub const MAX_CONTENT_BYTES: usize = 64 * 1024;

    /// Validate both producer-built and wire-decoded captures before admission.
    pub fn new(unsplit: ContextMessage, parts: Vec<ContextMessage>) -> Result<Self, &'static str> {
        if !(2..=Self::MAX_PARTS).contains(&parts.len()) {
            return Err("a captured turn requires 2..=16 ordered parts");
        }
        let cost = parts.iter().fold(unsplit.content_bytes(), |size, part| {
            size.saturating_add(part.content_bytes())
        });
        if cost > Self::MAX_CONTENT_BYTES {
            return Err("captured turn exceeds 64 KiB of semantic content");
        }
        Ok(Self { unsplit, parts })
    }

    /// Borrow the original utterance for older readers.
    pub fn unsplit(&self) -> &ContextMessage {
        &self.unsplit
    }

    /// Borrow the complete ordered cut for model and UI projection.
    pub fn parts(&self) -> &[ContextMessage] {
        &self.parts
    }
}
