//! Bounded, synchronous request/reply transport. Only host I/O suspends the
//! feed clock.
use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_json::value::RawValue;

use crate::watchdog::FeedBudget;
use crate::write_frame;
// Keep in sync with tau-harness/src/codemode/process.rs.
const MAX_REQUEST: usize = 200 * 1024;
const MAX_CONTROL_REPLY: usize = 200 * 1024;
const MAX_EVENT_REPLY: usize = 6656 * 1024;
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Reply<'a> {
    // Borrow until the event's expanded size or control frame size is checked.
    #[serde(borrow)]
    Ok(&'a RawValue),
    Error(&'a RawValue),
    Interrupt(bool),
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
            remaining: crate::remaining_memory(),
        }
    }

    /// Four copies of the compact wire value alone must fit. The fixed
    /// overhead in `charge` more than covers counting the `{"ok":…}` wrapper.
    pub(crate) fn admits_frame(&self, size: usize) -> bool {
        size <= self.remaining.min(crate::remaining_memory()) / 4
    }

    /// Conservatively charge strings, containers and their entries before
    /// decoding. A small JSON frame can expand into thousands of arena nodes.
    pub(crate) fn charge(&mut self, wire: &[u8]) -> bool {
        let mut quoted = false;
        let mut escaped = false;
        let mut slots = 1;
        for &byte in wire {
            if quoted {
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    quoted = false;
                }
            } else {
                quoted = byte == b'"';
                slots += usize::from(matches!(byte, b'"' | b'{' | b'[' | b':' | b','));
            }
        }
        // Allow for simultaneous JSON, value arena and interpreter storage,
        // geometric container growth, and the envelope/class nodes.
        let cost = 4096 + slots * 512 + wire.len() * 4;
        let Some(remaining) = self.remaining.checked_sub(cost) else {
            return false;
        };
        self.remaining = remaining;
        true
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
    serde_json::to_writer(&mut bytes, request).map_err(|error| error.to_string())?;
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
    let result = match serde_json::from_slice(&reply)? {
        Reply::Error(message) => {
            if reply.len() > MAX_CONTROL_REPLY {
                return Err(io::Error::other("oversized host error"));
            }
            Err(Failure::Host(serde_json::from_str(message.get())?))
        }
        Reply::Interrupt(true) => Err(Failure::Interrupt),
        Reply::Interrupt(false) => return Err(io::Error::other("invalid host interrupt reply")),
        Reply::Ok(value) => {
            let json = value.get();
            // A drained selection returns null without consuming an event.
            if json != "null" && replies.is_some_and(|budget| !budget.charge(json.as_bytes())) {
                return Ok(Err(Failure::Memory));
            }
            Ok(serde_json::from_str(json)?)
        }
    };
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

/// A writer that enforces the frame bound before buffering the JSON.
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
