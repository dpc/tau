//! VM-local handles. Progress is best effort; terminals have independent
//! custody.

use std::collections::{BTreeSet, VecDeque};
use std::sync::mpsc::SyncSender;

use serde_json::{Value, json};

mod log;

/// Limit live work separately from each of the progress and terminal queues.
#[derive(Clone, Copy)]
pub(super) struct Limits {
    /// Capacity charged until a routed tool terminates.
    pub(super) max_handles: usize,
    /// Maximum entries in each retention lane.
    pub(super) max_entries: usize,
    /// Compact JSON budget for best-effort updates.
    pub(super) update_bytes: usize,
    /// Budget for unread results and consumed snapshots, including across idle
    /// feeds.
    pub(super) terminal_bytes: usize,
}

/// Both outcomes own a readable handle. Only a live handle may start a tool.
pub(crate) enum Admission {
    Live(u64),
    Rejected(u64),
}

struct Item {
    handle: u64,
    terminal: bool,
    /// Store the bytes we charge, not a potentially much larger decoded JSON
    /// tree.
    payload: Box<[u8]>,
    /// Python display hints from the original routing decision, not producer
    /// data.
    display: Option<(String, Option<String>)>,
}

impl Item {
    /// Add hints outside the payload so await and recall see the same data
    /// without changing retention or the mapping passed to another tool.
    fn python_event(&self) -> Value {
        let mut event: Value = serde_json::from_slice(&self.payload).expect("retained event JSON");
        if let Some((name, command)) = &self.display {
            event["__tau_tool_name"] = name.as_str().into();
            event["__tau_tool_fmt_kind"] = if command.is_some() {
                "shell"
            } else {
                "default"
            }
            .into();
            if let Some(cmd) = command {
                event["__tau_tool_heading"] = json!([self.handle, cmd]);
            }
        }
        event
    }
}

enum Mode {
    Select,
    Wait,
    Peek,
    /// Python can request both a stream item and a terminal for one call.
    Resolve {
        updates: BTreeSet<u64>,
    },
}

struct Wait {
    handles: BTreeSet<u64>,
    mode: Mode,
    reply: SyncSender<Value>,
}

impl Wait {
    fn wants_update(&self, handle: u64) -> bool {
        match &self.mode {
            Mode::Select => self.handles.contains(&handle),
            Mode::Wait | Mode::Peek => false,
            Mode::Resolve { updates } => updates.contains(&handle),
        }
    }
}

/// All state is local to one live VM, never replayed.
pub(super) struct Events {
    limits: Limits,
    last_handle: u64,
    /// Python-only launch/completion deltas, independent of terminal custody.
    log: log::Log,
    /// Consumed Python snapshots borrow unused terminal capacity. Unlike
    /// unread results, they never pin the VM or satisfy another await.
    recent: VecDeque<Item>,
    recent_bytes: usize,
    /// Missing handles at or below this frontier may have expired rather than
    /// been consumed.
    expired_through: u64,
    /// Exact evictions until this bounded history spills to the frontier.
    expired: BTreeSet<u64>,
    live: BTreeSet<u64>,
    queue: VecDeque<Item>,
    /// Account updates and terminals independently, so progress cannot exhaust
    /// result space.
    entries: [usize; 2],
    bytes: [usize; 2],
    active: bool,
    canceled: bool,
    wait: Option<Wait>,
}

impl Events {
    /// Idle gaps may still retain live handles and unread terminals.
    pub(super) fn reclaimable(&self) -> bool {
        !self.active && self.live.is_empty() && self.queue.is_empty() && self.wait.is_none()
    }

    /// Create an idle VM with separate progress and result budgets.
    pub(super) fn new(limits: Limits) -> Self {
        Self {
            limits,
            last_handle: 0,
            log: Default::default(),
            recent: Default::default(),
            recent_bytes: 0,
            expired_through: 0,
            expired: Default::default(),
            live: Default::default(),
            queue: Default::default(),
            entries: [0; 2],
            bytes: [0; 2],
            active: false,
            canceled: false,
            wait: None,
        }
    }

    /// Begin the next feed without disturbing its predecessor’s terminals.
    pub(super) fn handoff(&mut self) {
        self.active = true;
        self.canceled = false;
    }

    /// Issue an immediately completed error instead of admitting excess work.
    pub(super) fn allocate(
        &mut self,
        session_full: bool,
        cancel: bool,
        python: Option<(&str, Option<&str>)>,
    ) -> Result<Admission, &'static str> {
        if !self.active {
            return Err("VM has no active snippet");
        }
        let handle = self
            .last_handle
            .checked_add(1)
            .ok_or("VM nested tool handle space exhausted")?;
        self.last_handle = handle;
        if let Some((name, command)) = python {
            self.log.launch(handle, name, command);
        }
        let admitted =
            !session_full && self.live.len() < self.limits.max_handles + usize::from(cancel);
        if admitted {
            self.live.insert(handle);
            Ok(Admission::Live(handle))
        } else {
            self.enqueue(
                handle,
                Some(json!({"error":"nested call capacity reached"})),
                true,
            );
            Ok(Admission::Rejected(handle))
        }
    }

    /// Check before projecting a potentially large producer payload.
    pub(super) fn wants(&self, handle: u64, terminal: bool) -> bool {
        self.live.contains(&handle)
            && (terminal
                || self.active && self.wait.as_ref().is_none_or(|w| w.wants_update(handle)))
    }

    /// Record one projected update or terminal; `None` represents projection
    /// overflow.
    pub(super) fn arrive(&mut self, handle: u64, value: Option<Value>, terminal: bool) {
        if !self.wants(handle, terminal) {
            return;
        }
        if terminal {
            self.live.remove(&handle);
        }
        self.enqueue(handle, value, terminal);
        if let Some(wait) = self.wait.take() {
            self.complete_or_park(wait);
        }
    }

    fn enqueue(&mut self, handle: u64, value: Option<Value>, terminal: bool) {
        let max_bytes = if terminal {
            self.limits.terminal_bytes
        } else {
            self.limits.update_bytes
        };
        // Projection bounds the individual serialized value before it reaches
        // the queue.
        let encoded = value
            .as_ref()
            .filter(|v| has_wire_headroom(v, 120))
            .and_then(|v| serde_json::to_vec(v).ok())
            .filter(|encoded| encoded.len() <= max_bytes);
        let display = if terminal {
            self.log
                .complete(handle, encoded.as_ref().and(value.as_ref()))
        } else {
            None
        };
        let payload = encoded
            .unwrap_or_else(|| {
                if terminal {
                    br#"{"error":"terminal result exceeds retention limit"}"#.to_vec()
                } else {
                    br#"{"update":{"omitted":true}}"#.to_vec()
                }
            })
            .into_boxed_slice();
        let bytes = payload.len();
        let lane = usize::from(terminal);
        if max_bytes < bytes || self.limits.max_entries == 0 {
            if terminal {
                self.record_expired(handle);
            }
            return;
        }
        while self.entries[lane] >= self.limits.max_entries || bytes > max_bytes - self.bytes[lane]
        {
            let i = self
                .queue
                .iter()
                .position(|e| e.terminal == terminal)
                .expect("nonempty queue lane");
            let old = self.remove(i);
            if terminal {
                self.record_expired(old.handle);
            }
        }
        self.entries[lane] += 1;
        self.bytes[lane] += bytes;
        if terminal {
            self.trim_recent();
        }
        self.queue.push_back(Item {
            handle,
            terminal,
            payload,
            display,
        });
    }

    /// Take only changes since the last Python snippet returned.
    pub(super) fn footer(&mut self) -> String {
        self.log.drain(self.last_handle)
    }

    fn trim_recent(&mut self) {
        while self.recent.len() > self.limits.max_entries - self.entries[1]
            || self.recent_bytes > self.limits.terminal_bytes - self.bytes[1]
        {
            let item = self.recent.pop_front().expect("recent result");
            self.recent_bytes -= item.payload.len();
        }
    }

    /// Snapshot without consuming, reviving a future or extending retention.
    pub(super) fn recall(&self, handle: u64) -> Value {
        if let Some(item) = self
            .queue
            .iter()
            .chain(&self.recent)
            .find(|e| e.terminal && e.handle == handle)
        {
            let event = item.python_event();
            return Value::Object(serde_json::Map::from_iter([("ok".into(), event)]));
        }
        let reason = if self.live.contains(&handle) {
            "still running; await its future from pending_calls()"
        } else if handle == 0 || handle > self.last_handle {
            "unknown in this VM"
        } else {
            "outside retention window"
        };
        json!({"error":format!("tool handle {handle} {reason}")})
    }

    fn record_expired(&mut self, handle: u64) {
        self.drop_updates(|h| h == handle);
        if handle > self.expired_through {
            self.expired.insert(handle);
            // Spill the smallest ID to keep the conservative range minimal.
            if self.expired.len() > self.limits.max_entries {
                self.expired_through = self.expired.pop_first().expect("overflow");
            }
        }
    }

    fn is_expired(&self, h: u64) -> bool {
        h <= self.expired_through || self.expired.contains(&h)
    }

    fn remove(&mut self, i: usize) -> Item {
        let e = self.queue.remove(i).expect("queued event");
        let lane = usize::from(e.terminal);
        self.bytes[lane] -= e.payload.len();
        self.entries[lane] -= 1;
        e
    }

    fn drop_updates(&mut self, omitted: impl Fn(u64) -> bool) {
        self.queue.retain(|e| {
            if !e.terminal && omitted(e.handle) {
                self.bytes[0] -= e.payload.len();
                self.entries[0] -= 1;
                false
            } else {
                true
            }
        });
    }

    /// Return sorted live and unread terminal handles, excluding progress.
    /// Reading this ephemeral inventory never consumes or registers interest.
    pub(super) fn pending_calls(&self) -> BTreeSet<u64> {
        self.live
            .iter()
            .copied()
            .chain(self.queue.iter().filter(|e| e.terminal).map(|e| e.handle))
            .collect()
    }

    /// Read the oldest selected event, park, or report exhaustion.
    pub(super) fn select(&mut self, handles: Vec<u64>, reply: SyncSender<Value>) {
        self.listen(handles.into_iter().collect(), Mode::Select, reply);
    }
    /// Consume only the aggregate terminal of this handle.
    pub(super) fn wait(&mut self, handle: u64, reply: SyncSender<Value>) {
        self.listen(BTreeSet::from([handle]), Mode::Wait, reply);
    }
    /// Preview a grouped wait member under normal FIFO retention.
    /// Previews still count against capacity: with C then A filling the
    /// queue, waiting for [A, B, C] can evict C when B arrives.
    pub(super) fn peek(&mut self, handle: u64, reply: SyncSender<Value>) {
        self.listen(BTreeSet::from([handle]), Mode::Peek, reply);
    }

    /// Commit after the worker has built the entire list. An intervening
    /// eviction is harmless: IDs never get reused within the VM.
    pub(super) fn consume(&mut self, handles: Vec<u64>, reply: SyncSender<Value>) {
        if self.canceled {
            send(reply, json!({"interrupt":true}));
        } else if !self.active
            || self.wait.is_some()
            || handles.len() > 1024
            || handles.iter().any(|&h| h == 0 || h > self.last_handle)
        {
            send(reply, json!({"error":"invalid wait commit"}));
        } else {
            let handles: BTreeSet<_> = handles.into_iter().collect();
            self.queue.retain(|e| {
                if e.terminal && handles.contains(&e.handle) {
                    self.bytes[1] -= e.payload.len();
                    self.entries[1] -= 1;
                    false
                } else {
                    true
                }
            });
            send(reply, json!({"ok":null}));
        }
    }

    /// Wait for one interested future, keyed by handle and lane. Scheme's
    /// wait/select protocol and exhaustion semantics remain unchanged.
    pub(super) fn resolve(
        &mut self,
        terminals: Vec<u64>,
        updates: Vec<u64>,
        reply: SyncSender<Value>,
    ) {
        let n = terminals.len() + updates.len();
        if n == 0 || terminals.len() > 4096 || updates.len() > 4096 {
            send(reply, json!({"error":"invalid resolver window"}));
            return;
        }
        let handles = terminals
            .into_iter()
            .chain(updates.iter().copied())
            .collect();
        self.listen(
            handles,
            Mode::Resolve {
                updates: updates.into_iter().collect(),
            },
            reply,
        );
    }

    fn listen(&mut self, handles: BTreeSet<u64>, mode: Mode, reply: SyncSender<Value>) {
        if self.canceled {
            send(reply, json!({"interrupt":true}));
            return;
        }
        if !self.active || self.wait.is_some() {
            send(reply, json!({"error":"VM cannot wait"}));
            return;
        }
        if let Some(h) = handles.iter().find(|&&h| h == 0 || h > self.last_handle) {
            let message = format!("unknown tool handle {h}");
            if let Mode::Resolve { updates } = mode {
                send(
                    reply,
                    json!({"ok":[h,updates.contains(h),{"invalid": message}]}),
                );
            } else {
                send(reply, json!({"error":message}));
            }
            return;
        }
        let wait = Wait {
            handles,
            mode,
            reply,
        };
        self.drop_updates(|h| !wait.wants_update(h));
        self.complete_or_park(wait);
    }

    fn resolve_or_park(&mut self, wait: Wait) {
        // An expired interest must not park behind a noisy live stream.
        let retained: BTreeSet<_> = self
            .queue
            .iter()
            .filter(|e| e.terminal)
            .map(|e| e.handle)
            .collect();
        if let Some(h) = wait
            .handles
            .iter()
            .find(|h| !self.live.contains(h) && !retained.contains(h))
        {
            let update = wait.wants_update(*h);
            let event = if update {
                Value::Null
            } else if self.is_expired(*h) {
                json!({"error":format!("tool handle {h} outside retention window")})
            } else {
                json!({"error":"tool result already consumed"})
            };
            send(wait.reply, json!({"ok":[h,update,event]}));
        } else if let Some(i) = self
            .queue
            .iter()
            .position(|e| wait.handles.contains(&e.handle))
        {
            let item = &self.queue[i];
            let h = item.handle;
            let update = wait.wants_update(h);
            // Reading EOF leaves the aggregate terminal in host custody.
            let event: Value = if update && item.terminal {
                Value::Null
            } else {
                let item = self.remove(i);
                let event = item.python_event();
                if item.terminal {
                    // Transfer custody within the same budget; total usage is
                    // unchanged.
                    self.recent_bytes += item.payload.len();
                    self.recent.push_back(item);
                }
                event
            };
            send(wait.reply, json!({"ok":[h,update,event]}));
        } else {
            self.wait = Some(wait);
        }
    }

    fn complete_or_park(&mut self, mut wait: Wait) {
        if matches!(wait.mode, Mode::Resolve { .. }) {
            return self.resolve_or_park(wait);
        }
        let select = matches!(wait.mode, Mode::Select);
        if let Some(i) = self
            .queue
            .iter()
            .position(|e| wait.handles.contains(&e.handle) && (select || e.terminal))
        {
            let item = &self.queue[i];
            let event: Value = serde_json::from_slice(&item.payload).expect("retained event JSON");
            if matches!(wait.mode, Mode::Peek) {
                send(wait.reply, json!({"ok":[true,event]}));
            } else {
                let handle = self.remove(i).handle;
                let value = if select {
                    json!([handle, event])
                } else {
                    event
                };
                send(wait.reply, json!({"ok":value}));
            }
            return;
        }
        let expired = wait
            .handles
            .iter()
            .find(|&&h| self.is_expired(h) && !self.live.contains(&h))
            .copied();
        // A consumed handle can never become live again. Forget it before
        // unrelated evictions can move the fallback frontier past it.
        wait.handles.retain(|h| self.live.contains(h));
        if expired.is_none() && !wait.handles.is_empty() {
            self.wait = Some(wait);
            return;
        }
        let error = expired.map(|h| format!("tool handle {h} outside retention window"));
        let reply = if select {
            match error {
                Some(error) => json!({"error":error}),
                None => json!({"ok":null}),
            }
        } else {
            let event = json!({"error":error.as_deref().unwrap_or("tool result already consumed")});
            if matches!(wait.mode, Mode::Peek) {
                json!({"ok":[false,event]})
            } else {
                json!({"ok":event})
            }
        };
        send(wait.reply, reply);
    }

    /// Interrupt the suspended operation and all later waits in this feed.
    pub(super) fn cancel_wait(&mut self) {
        self.canceled = true;
        if let Some(wait) = self.wait.take() {
            send(wait.reply, json!({"interrupt":true}));
        }
    }
    /// Release transient progress when no successor is queued.
    pub(super) fn idle(&mut self) {
        self.active = false;
        self.cancel_wait();
        self.drop_updates(|_| true);
    }
}

/// Leave room for the worker reply envelopes under serde_json's recursion
/// limit.
fn has_wire_headroom(value: &Value, levels: usize) -> bool {
    if levels == 0 {
        return false;
    }
    match value {
        Value::Array(items) => items.iter().all(|v| has_wire_headroom(v, levels - 1)),
        Value::Object(fields) => fields.values().all(|v| has_wire_headroom(v, levels - 1)),
        _ => true,
    }
}

fn send(reply: SyncSender<Value>, value: Value) {
    let _ = reply.try_send(value);
}

#[cfg(test)]
mod tests;
