//! Bounded streaming sink for complete JSONL rows.

use std::io::{Result, Write};

pub(super) const ROW_LIMIT: usize = 32 * 1024;

/// Discards an oversized row through its newline. Once the aggregate budget is
/// exhausted, no later rows are admitted even if they would fit.
#[derive(Default)]
pub(super) struct JsonlPrefix {
    /// Complete rows for blob publication.
    pub(super) bytes: Vec<u8>,
    /// At least one row exceeded a budget.
    pub(super) truncated: bool,
    /// Maximum published bytes.
    limit: usize,
    /// At most one eligible row of scratch space.
    row: Vec<u8>,
    /// The current row exceeded the row budget.
    skipping: bool,
    /// End of the admitted prefix.
    full: bool,
}
impl JsonlPrefix {
    /// Bound the final artifact and any transient line buffering.
    pub(super) fn new(limit: usize) -> Self {
        Self {
            limit,
            ..Default::default()
        }
    }
}
impl Write for JsonlPrefix {
    fn write(&mut self, bytes: &[u8]) -> Result<usize> {
        for part in bytes.split_inclusive(|&b| b == b'\n') {
            if self.full {
                break;
            }
            if self.row.len().saturating_add(part.len()) > ROW_LIMIT {
                self.skipping = true;
                self.truncated = true;
            }
            if !self.skipping {
                self.row.extend_from_slice(part);
            }
            if part.ends_with(b"\n") {
                if !self.skipping && self.bytes.len() + self.row.len() <= self.limit {
                    self.bytes.extend_from_slice(&self.row);
                } else if !self.skipping {
                    self.full = true;
                    self.truncated = true;
                }
                self.row.clear();
                self.skipping = false;
            }
        }
        Ok(bytes.len())
    }
    fn flush(&mut self) -> Result<()> {
        Ok(())
    }
}
