//! Project only committed, explicitly selected inner reports. Limit JSON
//! conversion before materializing copies of potentially large tool payloads.

use std::io::{self, Write};

use serde::Serialize;
use serde_json::{Value, json};
use tau_proto::{CborValue, Event, ToolCallId, ToolOutput, ToolResultKind};

use super::Runtime;

/// A checked sink bounds every serialization before allocating a Python view.
struct Bounded(Vec<u8>);

impl Write for Bounded {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > 64 * 1024 - self.0.len() {
            return Err(io::Error::other("exec event too large"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn bounded(value: &impl Serialize) -> Option<Value> {
    let mut out = Bounded(Vec::new());
    serde_json::to_writer(&mut out, value).ok()?;
    serde_json::from_slice(&out.0).ok()
}

fn machine(value: &CborValue, buffered_shell: bool) -> Option<Value> {
    let raw = bounded(value)?;
    if buffered_shell {
        return Some(raw);
    }
    if let Ok(output) = ToolOutput::from_cbor(value) {
        return output
            .machine_data()
            .map_or_else(|| Some(json!(output.body_text())), bounded);
    }
    Some(raw)
}

fn source(event: &Event) -> Option<(&ToolCallId, bool)> {
    match event {
        Event::ToolProgress(p) => Some((&p.call_id, false)),
        Event::ProviderToolResult(r) if r.kind == ToolResultKind::Final => Some((&r.call_id, true)),
        Event::ProviderToolError(e) => Some((&e.call_id, true)),
        Event::ToolCancelled(c) => Some((&c.call_id, true)),
        _ => None,
    }
}

fn project(event: &Event, buffered_shell: bool) -> Option<Value> {
    Some(match event {
        Event::ProviderToolResult(r) => json!({"result": machine(&r.result, buffered_shell)?}),
        Event::ProviderToolError(e) => {
            json!({"error":bounded(&e.message)?,"details": e.details.as_ref().map(|v| machine(v, buffered_shell)).unwrap_or(Some(Value::Null))?})
        }
        Event::ToolCancelled(_) => json!({"cancelled":true}),
        Event::ToolProgress(p) => json!({"update":bounded(p)?}),
        _ => return None,
    })
}

impl Runtime {
    pub(crate) fn observe(&mut self, event: &Event) {
        if self.vms.is_empty() {
            return;
        }
        let Some((id, terminal)) = source(event) else {
            return;
        };
        for vm in self.vms.values_mut() {
            let Some(source) = vm.calls.get(id).copied() else {
                continue;
            };
            let handle = source.handle;
            if terminal {
                vm.calls.remove(id);
            }
            if vm.events.wants(handle)
                && let Some(value) = project(event, source.buffered_shell)
            {
                vm.events.arrive(handle, value, terminal);
            } else {
                vm.events.overflow(handle, terminal);
            }
            break;
        }
    }
}
