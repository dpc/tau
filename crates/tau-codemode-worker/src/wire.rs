//! Bounded, synchronous request/reply transport. Only host I/O suspends the
//! feed clock.
use std::io::{self, Read, Write};

use ciborium_ll::{Decoder, Header};
use serde::Serialize;
use serde_json::Value;

use crate::shared::{remaining_memory, write_frame};
use crate::watchdog::FeedBudget;
// Keep in sync with tau-harness/src/codemode/process.rs.
const MAX_REQUEST: usize = 200 * 1024;
const MAX_CONTROL_REPLY: usize = 200 * 1024;
const MAX_EVENT_REPLY: usize = 6656 * 1024;
fn pull(bytes: &mut &[u8]) -> io::Result<Header> {
    Decoder::from(bytes)
        .pull()
        .map_err(|_| io::Error::other("invalid host CBOR header"))
}

/// Parse the single-entry envelope without materializing its value.
fn envelope<'a>(bytes: &mut &'a [u8]) -> io::Result<&'a [u8]> {
    if pull(bytes)? != Header::Map(Some(1)) {
        return Err(io::Error::other("invalid host envelope"));
    }
    let Header::Text(Some(len)) = pull(bytes)? else {
        return Err(io::Error::other("invalid host reply tag"));
    };
    bytes
        .split_off(..len)
        .ok_or_else(|| io::Error::other("short host reply tag"))
}

/// Host replies are definite-length CBOR maps emitted from JSON-shaped
/// values. Inspect headers in place; even a tiny array can expand to tens
/// of thousands of arena nodes. Skip text without copying it.
fn slots(bytes: &mut &[u8], depth: usize) -> io::Result<usize> {
    let header = pull(bytes)?;
    let count = match header {
        Header::Text(Some(len)) => {
            *bytes = bytes
                .get(len..)
                .ok_or_else(|| io::Error::other("short reply string"))?;
            return Ok(2);
        }
        Header::Array(Some(len)) => len,
        Header::Map(Some(len)) => len.saturating_mul(2),
        Header::Positive(_) | Header::Negative(_) | Header::Float(_) | Header::Simple(_) => {
            return Ok(1);
        }
        _ => return Err(io::Error::other("unexpected host CBOR item")),
    };
    if 127 <= depth || bytes.len() < count {
        return Err(io::Error::other("invalid host container"));
    }
    let mut total = 1;
    for _ in 0..count {
        total += slots(bytes, depth + 1)?;
    }
    Ok(total)
}

/// Budgets decoded values while the interpreter is suspended, including the
/// final list assembly and its import into the VM.
pub(crate) struct ReplyBudget {
    /// Unspent portion of the interpreter's soft limit at the start of the
    /// wait.
    remaining: usize,
}

impl ReplyBudget {
    pub(crate) fn new() -> Self {
        Self {
            remaining: remaining_memory(),
        }
    }

    /// Four copies of the compact wire value alone must fit. The fixed
    /// overhead in `charge` more than covers counting the `{"ok":…}` wrapper.
    pub(crate) fn admits_frame(&self, size: usize) -> bool {
        size <= self.remaining.min(remaining_memory()) / 4
    }

    /// Charge the entire successful event before materializing it. Control
    /// errors and interrupts take precedence even with no budget left.
    fn charge(&mut self, wire: &[u8]) -> io::Result<bool> {
        if wire == [0xf6] {
            return Ok(true);
        } // Null: drained selection.
        let mut rest = wire;
        let slots = slots(&mut rest, 1)?;
        if !rest.is_empty() {
            return Err(io::Error::other("trailing host payload"));
        }
        // Allow for simultaneous CBOR, value arena and interpreter storage,
        // geometric container growth, and the envelope/class nodes.
        let cost = 4096 + slots * 512 + wire.len() * 4;
        let Some(remaining) = self.remaining.checked_sub(cost) else {
            return Ok(false);
        };
        self.remaining = remaining;
        Ok(true)
    }
}

/// Recoverable errors. A transport or decoding failure instead retires the VM.
pub(crate) enum Failure {
    Memory,
    Interrupt,
    Host(String),
}

pub(crate) fn encode(request: &impl Serialize) -> Result<Vec<u8>, String> {
    let mut bytes = FrameBuffer(Vec::new());
    ciborium::into_writer(request, &mut bytes).map_err(|error| error.to_string())?;
    Ok(bytes.0)
}

pub(crate) fn exchange(
    bytes: Vec<u8>,
    replies: Option<&mut ReplyBudget>,
    input: &mut impl Read,
    output: &mut impl Write,
    budget: &mut FeedBudget<'_>,
) -> io::Result<Result<Value, Failure>> {
    budget.pause()?;
    write_frame(output, &bytes)?;
    drop(bytes);
    receive(replies, input, budget)
}

/// Read a correlated event body after its compact header.
pub(crate) fn receive(
    replies: Option<&mut ReplyBudget>,
    input: &mut impl Read,
    budget: &mut FeedBudget<'_>,
) -> io::Result<Result<Value, Failure>> {
    let reply = read_reply(input, replies.as_deref())?;
    budget.resume()?;
    let Some(reply) = reply else {
        return Ok(Err(Failure::Memory));
    };
    let mut bytes = reply.as_slice();
    let result = match envelope(&mut bytes)? {
        b"error" if reply.len() <= MAX_CONTROL_REPLY => Err(Failure::Host(
            ciborium::from_reader(&mut bytes).map_err(io::Error::other)?,
        )),
        b"interrupt" if bytes == [0xf5] => return Ok(Err(Failure::Interrupt)),
        b"ok" => {
            if let Some(budget) = replies
                && !budget.charge(bytes)?
            {
                return Ok(Err(Failure::Memory));
            }
            Ok(
                ciborium::de::from_reader_with_recursion_limit(&mut bytes, 127)
                    .map_err(io::Error::other)?,
            )
        }
        _ => return Err(io::Error::other("invalid host reply")),
    };
    if !bytes.is_empty() {
        return Err(io::Error::other("trailing host reply"));
    }
    Ok(result)
}

/// A valid but unaffordable event has already been consumed at the host.
/// Drain just that frame so the next exchange can use the same stream.
fn read_reply(input: &mut impl Read, replies: Option<&ReplyBudget>) -> io::Result<Option<Vec<u8>>> {
    let mut header = [0; 4];
    input.read_exact(&mut header)?;
    let mut size = u32::from_be_bytes(header) as usize;
    if MAX_EVENT_REPLY < size {
        return Err(io::Error::other("oversized host reply"));
    }
    // Always read small frames so interrupts and callback errors take
    // precedence over memory pressure, even late in a grouped wait.
    if MAX_CONTROL_REPLY < size {
        let Some(replies) = replies else {
            return Err(io::Error::other("oversized host control reply"));
        };
        if !replies.admits_frame(size) {
            let mut scratch = [0; 8192];
            while 0 < size {
                let chunk = size.min(scratch.len());
                input.read_exact(&mut scratch[..chunk])?;
                size -= chunk;
            }
            return Ok(None);
        }
    }
    let mut body = vec![0; size];
    input.read_exact(&mut body)?;
    Ok(Some(body))
}

/// A writer that enforces the frame bound before buffering the CBOR.
struct FrameBuffer(Vec<u8>);

impl Write for FrameBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if MAX_REQUEST - self.0.len() < bytes.len() {
            return Err(io::Error::other("host request exceeds 200 KiB"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
