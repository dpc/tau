//! Byte-limit diagnostics shared by the directory codec and its callers.

use std::{fmt, io};

/// The byte count checked at a particular stage of a blob transfer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SizeLimitKind {
    /// Complete stored original (compressed for a directory).
    Stored,
    /// Aggregate logical bytes of regular files in a directory.
    Expanded,
    /// Uncompressed tar stream including headers, padding and end blocks.
    Stream,
    /// Declared length of an individual archive member.
    Member,
}

impl SizeLimitKind {
    /// Returns the stable name used in transfer diagnostics.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stored => "stored",
            Self::Expanded => "expanded",
            Self::Stream => "stream",
            Self::Member => "member",
        }
    }
}

/// A byte-limit failure, possibly detected before measuring the entire input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SizeLimitExceeded {
    /// The byte budget that rejected the input.
    pub kind: SizeLimitKind,
    /// Effective maximum number of bytes.
    pub limit_bytes: u64,
    /// Exact size or the minimum observed before stopping early.
    pub observed_bytes: u64,
    /// Whether the full size is unknown and the observation is a lower bound.
    pub at_least: bool,
}

impl fmt::Display for SizeLimitExceeded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let minimum = if self.at_least { "at least " } else { "" };
        write!(
            f,
            "blob exceeds the {} byte limit ({minimum}{} bytes; limit {} bytes)",
            self.kind.as_str(),
            self.observed_bytes,
            self.limit_bytes,
        )
    }
}

impl std::error::Error for SizeLimitExceeded {}

/// A running byte budget that can report where a partial count crossed its cap.
pub(crate) struct ByteBudget {
    /// Stage that owns the budget.
    kind: SizeLimitKind,
    /// Effective limit before any bytes were consumed.
    limit: u64,
    /// Bytes still available.
    remaining: u64,
}

impl ByteBudget {
    pub(crate) fn new(kind: SizeLimitKind, limit: u64) -> Self {
        Self {
            kind,
            limit,
            remaining: limit,
        }
    }

    pub(crate) fn remaining(&self) -> u64 {
        self.remaining
    }

    pub(crate) fn check(&self, count: u64) -> io::Result<()> {
        if count > self.remaining {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                SizeLimitExceeded {
                    kind: self.kind,
                    limit_bytes: self.limit,
                    observed_bytes: (self.limit - self.remaining).saturating_add(count),
                    at_least: true,
                },
            ));
        }
        Ok(())
    }

    pub(crate) fn consume(&mut self, count: u64) -> io::Result<()> {
        self.check(count)?;
        self.remaining -= count;
        Ok(())
    }
}
