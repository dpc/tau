//! Process and snippet limits common to both workers.
use std::io::{self, Read, Write};
use std::sync::atomic::Ordering;

use monty_types::{BASELINE_MEMORY, LIVE_MEMORY};
use serde::Serialize;
#[global_allocator]
static ALLOCATOR: monty_alloc::LimitedAllocator = monty_alloc::LimitedAllocator;

pub(crate) const MAX_CODE: usize = 32 * 1024;
pub(crate) const MAX_OUTPUT: usize = 16 * 1024;
pub(crate) const HEAP_BYTES: usize = 32 * 1024 * 1024;

/// Soft-limit headroom for importing host values into the interpreter.
pub(crate) fn remaining_memory() -> usize {
    let used = LIVE_MEMORY
        .load(Ordering::Relaxed)
        .saturating_sub(BASELINE_MEMORY.load(Ordering::Relaxed));
    HEAP_BYTES.saturating_sub(used)
}

#[derive(Serialize)]
pub(crate) struct Outcome {
    /// A Scheme handle read issued an implicit wait during this feed.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) implicit_wait: bool,
    /// Combined captured stdout and stderr in emission order.
    pub(crate) printed: String,
    /// Final expression or exception text.
    pub(crate) result: Result<String, String>,
    /// Optional final answer request, independent of the display budget.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) finish: Option<String>,
    /// Optional nonterminal transcript output, mutually exclusive with finish.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) print_user: Option<String>,
}

pub(crate) fn read_frame(
    input: &mut impl Read,
    limit: usize,
    oversize: &'static str,
) -> io::Result<Option<Vec<u8>>> {
    let mut header = [0; 4];
    if input.read(&mut header[..1])? == 0 {
        return Ok(None);
    }
    input.read_exact(&mut header[1..])?;
    let size = u32::from_be_bytes(header) as usize;
    if limit < size {
        return Err(io::Error::other(oversize));
    }
    let mut body = vec![0; size];
    input.read_exact(&mut body)?;
    Ok(Some(body))
}

pub(crate) fn write_frame(output: &mut impl Write, body: &[u8]) -> io::Result<()> {
    let size = u32::try_from(body.len()).map_err(io::Error::other)?;
    output.write_all(&size.to_be_bytes())?;
    output.write_all(body)?;
    output.flush()
}
