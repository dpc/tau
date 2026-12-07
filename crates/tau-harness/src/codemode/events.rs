//! VM-local delivery of nested tool output to explicit `select` calls.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io;
use std::sync::mpsc::SyncSender;

use serde_json::{Value, json};

const OVERFLOW_EVENT: &str = r#"{"error":"event buffer overflow"}"#;
const OVERFLOW_BYTES: usize = OVERFLOW_EVENT.len();

/// Per-VM admission and retention limits, including space reserved for errors.
pub(super) struct Limits {
    /// Maximum number of retained sources (live, or terminal with unread
    /// output).
    pub(super) max_handles: usize,
    /// Maximum number of normal events plus one reserved slot per retained
    /// source.
    pub(super) max_entries: usize,
    /// Maximum compact JSON event bytes plus reserved overflow event bytes.
    pub(super) max_bytes: usize,
}

/// Nested event state for one VM, driven serially by the harness loop.
pub(super) struct Events {
    /// Admission and queue bounds.
    limits: Limits,
    /// Highest issued handle. Missing handles below this frontier are
    /// exhausted.
    last_handle: u64,
    /// Sources whose tool is still running or whose output has not been
    /// drained.
    sources: BTreeMap<u64, Source>,
    /// Buffered events and overflow markers, in arrival order.
    queue: VecDeque<Event>,
    /// Count of normal events, excluding the source reservations.
    payload_entries: usize,
    /// Compact JSON bytes of normal events, excluding the source reservations.
    payload_bytes: usize,
    /// Whether a snippet is active and events may be buffered.
    active: bool,
    /// Sticky cancellation of the current snippet.
    canceled: bool,
    /// The suspended select of the active snippet, if any.
    wait: Option<Wait>,
}

struct Source {
    /// Whether the harness still expects a tool terminal.
    running: bool,
    /// Whether delivery has been permanently closed by overflow.
    overflowed: bool,
    /// Number of entries for this source, including an unread overflow marker.
    unread: usize,
}

struct Event {
    /// Originating VM-local handle.
    handle: u64,
    /// Normal output, or a marker backed by the source's overflow reservation.
    payload: Payload,
}

enum Payload {
    Event { value: Value, bytes: usize },
    Overflow,
}

struct Wait {
    /// Selected sources still tracked by the VM at the time of the call.
    handles: BTreeSet<u64>,
    /// Fresh, single-response channel with at least one slot.
    reply: SyncSender<Value>,
}

impl Events {
    /// Creates an idle VM delivery state. A snippet starts with
    /// [`Self::handoff`].
    pub(super) fn new(limits: Limits) -> Self {
        Self {
            limits,
            last_handle: 0,
            sources: BTreeMap::new(),
            queue: VecDeque::new(),
            payload_entries: 0,
            payload_bytes: 0,
            active: false,
            canceled: false,
            wait: None,
        }
    }

    /// Starts a snippet, retaining output from its immediate predecessor, if
    /// any.
    pub(super) fn handoff(&mut self) {
        assert!(self.wait.is_none(), "previous snippet still selecting");
        self.active = true;
        self.canceled = false;
    }

    /// Admits a new nested tool before it is started.
    pub(super) fn allocate(&mut self) -> Result<u64, &'static str> {
        if !self.active {
            return Err("VM has no active snippet");
        }
        if self.sources.len() >= self.limits.max_handles {
            return Err("VM has too many nested tool handles");
        }
        // Reserve one overflow marker per source before allowing any arrivals.
        // On overflow we can then report loss without evicting another source.
        if self.remaining_entries() == 0 || self.remaining_bytes() < OVERFLOW_BYTES {
            return Err("VM event buffer has no space for a new source");
        }
        let handle = self
            .last_handle
            .checked_add(1)
            .ok_or("VM nested tool handle space exhausted")?;
        self.last_handle = handle;
        self.sources.insert(
            handle,
            Source {
                running: true,
                overflowed: false,
                unread: 0,
            },
        );
        Ok(handle)
    }

    /// Checks whether an arrival would be eligible for buffering before
    /// projection.
    ///
    /// The harness must still report a terminal to release the outstanding
    /// source.
    pub(super) fn wants(&self, handle: u64) -> bool {
        self.active
            && self
                .wait
                .as_ref()
                .is_none_or(|wait| wait.handles.contains(&handle))
            && self
                .sources
                .get(&handle)
                .is_some_and(|source| source.running && !source.overflowed)
    }

    /// Records one tool update or terminal, if its handle is still tracked.
    pub(super) fn arrive(&mut self, handle: u64, event: Value, terminal: bool) {
        self.arrive_inner(handle, Some(event), terminal);
    }

    /// Records an arrival too large for the caller to project to JSON.
    ///
    /// On an uninterested source, this only records terminal bookkeeping.
    pub(super) fn overflow(&mut self, handle: u64, terminal: bool) {
        self.arrive_inner(handle, None, terminal);
    }

    fn arrive_inner(&mut self, handle: u64, event: Option<Value>, terminal: bool) {
        let interested = self.wants(handle);
        let Some(source) = self.sources.get_mut(&handle) else {
            return;
        };
        if !source.running {
            return;
        }
        source.running = !terminal;
        if interested {
            self.enqueue(handle, event);
        }
        self.reclaim(handle);
        if let Some(wait) = self.wait.take() {
            self.complete_or_park(wait);
        }
    }

    /// Consumes the oldest selected event, replies with null if exhausted, or
    /// parks.
    ///
    /// Pass a fresh one-shot channel with at least one slot so replies never
    /// block the harness loop.
    pub(super) fn select(&mut self, handles: Vec<u64>, reply: SyncSender<Value>) {
        if self.canceled {
            send(reply, json!({"interrupt": true}));
        } else if !self.active {
            send(reply, json!({"error": "VM has no active snippet"}));
        } else if self.wait.is_some() {
            send(reply, json!({"error": "VM already has a pending select"}));
        } else {
            self.install_select(handles, reply);
        }
    }

    /// Interrupts the parked select, if any, and every later select in this
    /// snippet.
    pub(super) fn cancel_wait(&mut self) {
        self.canceled = true;
        if let Some(wait) = self.wait.take() {
            send(wait.reply, json!({"interrupt": true}));
        }
    }

    /// Stops buffering and drops unread output, retaining still-running tools.
    pub(super) fn idle(&mut self) {
        self.active = false;
        self.cancel_wait();
        self.canceled = false;
        self.discard(|_| true);
    }

    fn install_select(&mut self, handles: Vec<u64>, reply: SyncSender<Value>) {
        let mut selected = BTreeSet::new();
        for handle in handles {
            if handle == 0 || handle > self.last_handle {
                send(
                    reply,
                    json!({"error": format!("unknown tool handle {handle}")}),
                );
                return;
            }
            if self.sources.contains_key(&handle) {
                selected.insert(handle);
            }
        }
        self.discard(|handle| !selected.contains(&handle));
        self.complete_or_park(Wait {
            handles: selected,
            reply,
        });
    }

    fn complete_or_park(&mut self, wait: Wait) {
        if let Some(index) = self
            .queue
            .iter()
            .position(|event| wait.handles.contains(&event.handle))
        {
            let Event { handle, payload } = self.queue.remove(index).expect("event index");
            self.debit(handle, &payload);
            self.reclaim(handle);
            let value = match payload {
                Payload::Event { value, .. } => value,
                Payload::Overflow => serde_json::from_str(OVERFLOW_EVENT).expect("overflow JSON"),
            };
            send(wait.reply, json!({"ok": [handle, value]}));
        } else if wait.handles.iter().any(|handle| {
            self.sources
                .get(handle)
                .is_some_and(|source| source.running && !source.overflowed)
        }) {
            self.wait = Some(wait);
        } else {
            send(wait.reply, json!({"ok": null}));
        }
    }

    fn enqueue(&mut self, handle: u64, value: Option<Value>) {
        let sized = value
            .filter(|_| self.remaining_entries() != 0)
            .and_then(|value| {
                bounded_size(&value, self.remaining_bytes()).map(|bytes| (value, bytes))
            });
        let payload = if let Some((value, bytes)) = sized {
            self.payload_entries += 1;
            self.payload_bytes += bytes;
            Payload::Event { value, bytes }
        } else {
            self.drop_events(|source| source == handle);
            Payload::Overflow
        };
        let source = self.sources.get_mut(&handle).expect("arriving source");
        source.overflowed = matches!(payload, Payload::Overflow);
        source.unread += 1;
        self.queue.push_back(Event { handle, payload });
    }

    fn remaining_entries(&self) -> usize {
        self.limits.max_entries - self.sources.len() - self.payload_entries
    }

    fn remaining_bytes(&self) -> usize {
        self.limits.max_bytes - self.sources.len() * OVERFLOW_BYTES - self.payload_bytes
    }

    fn debit(&mut self, handle: u64, payload: &Payload) {
        self.sources
            .get_mut(&handle)
            .expect("buffered source")
            .unread -= 1;
        if let Payload::Event { bytes, .. } = payload {
            self.payload_entries -= 1;
            self.payload_bytes -= bytes;
        }
    }

    fn discard(&mut self, omitted: impl FnMut(u64) -> bool) {
        self.drop_events(omitted);
        self.sources
            .retain(|_, source| source.running || source.unread != 0);
    }

    fn drop_events(&mut self, mut omitted: impl FnMut(u64) -> bool) {
        let count = self.queue.len();
        for _ in 0..count {
            let event = self.queue.pop_front().expect("buffered event");
            if omitted(event.handle) {
                self.debit(event.handle, &event.payload);
            } else {
                self.queue.push_back(event);
            }
        }
    }

    fn reclaim(&mut self, handle: u64) {
        if self
            .sources
            .get(&handle)
            .is_some_and(|source| !source.running && source.unread == 0)
        {
            self.sources.remove(&handle);
        }
    }
}

fn send(reply: SyncSender<Value>, value: Value) {
    let _ = reply.try_send(value);
}

/// Measures compact JSON without materializing a second copy of the event.
fn bounded_size(value: &Value, available: usize) -> Option<usize> {
    let mut counter = Remaining(available);
    serde_json::to_writer(&mut counter, value).ok()?;
    Some(available - counter.0)
}

/// Serialization budget in bytes, decremented in place by the serializer.
struct Remaining(usize);

impl io::Write for Remaining {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self
            .0
            .checked_sub(bytes.len())
            .ok_or_else(|| io::Error::from(io::ErrorKind::WriteZero))?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests;
