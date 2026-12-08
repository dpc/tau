//! Local completion of one admitted pinned frame.

use std::sync::{Arc, Mutex, mpsc};

use crate::{ClientError, ClientResult};

/// One per-writer slot held until both the writer and ticket release it.
#[derive(Debug)]
struct CompletionSlot(Arc<Mutex<usize>>);

impl Drop for CompletionSlot {
    fn drop(&mut self) {
        *self.0.lock().expect("lock ticket debt") -= 1;
    }
}

/// The admitted frame lacks proof of a successful local flush. Peer receipt
/// and commit are unknown; this is not authority to retry or retarget.
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub struct PinnedWriteUnknown;

impl std::fmt::Display for PinnedWriteUnknown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("admitted pinned frame has no local flush confirmation")
    }
}

impl std::error::Error for PinnedWriteUnknown {}

/// A bounded, one-shot local write ticket. Dropping it leaves the frame in FIFO
/// order.
#[derive(Debug)]
pub struct PinnedWriteTicket {
    /// Correlation taken from the exact admitted request.
    request_id: String,
    /// Disconnection without a value means local completion is unknown.
    flushed: mpsc::Receiver<()>,
    /// Retained results count against this writer's completion budget.
    _slot: Arc<CompletionSlot>,
}

impl PinnedWriteTicket {
    pub(crate) fn reserve(
        request_id: String,
        debt: &Arc<Mutex<usize>>,
    ) -> ClientResult<(Self, FlushWitness)> {
        {
            let mut count = debt.lock().expect("lock ticket debt");
            if *count == crate::detached_output::MAX_FRAMES {
                return Err(ClientError::Overloaded);
            }
            *count += 1;
        }
        let slot = Arc::new(CompletionSlot(Arc::clone(debt)));
        let (tx, rx) = mpsc::channel();
        Ok((
            Self {
                request_id,
                flushed: rx,
                _slot: Arc::clone(&slot),
            },
            FlushWitness { flushed: tx, slot },
        ))
    }

    /// Return the correlation carried on the wire.
    pub fn request_id(&self) -> &str {
        &self.request_id
    }

    /// Wait outside the publication fence, on a worker other than the reader.
    /// Success proves local encode, write and flush only. The canonical result
    /// arrives independently through the protocol reader.
    pub fn wait(self) -> Result<(), PinnedWriteUnknown> {
        self.flushed.recv().map_err(|_| PinnedWriteUnknown)
    }
}

/// The writer signals once after the frame's transport flush succeeds.
pub(crate) struct FlushWitness {
    /// Drop writer debt before disconnecting the channel on an unknown write.
    slot: Arc<CompletionSlot>,
    /// Only successful completion sends a value.
    flushed: mpsc::Sender<()>,
}

impl FlushWitness {
    pub(crate) fn flushed(self) {
        drop(self.slot);
        let _ = self.flushed.send(());
    }
}
