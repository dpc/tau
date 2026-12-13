//! Project only committed, explicitly selected inner reports. Limit JSON
//! conversion before materializing copies of potentially large tool payloads.

use std::io::{self, Write};

use serde::ser::SerializeMap;
use serde::{Serialize, Serializer};
use serde_json::{Value, json};
use tau_proto::{
    CborValue, Event, ProgressUpdate, ToolCallId, ToolName, ToolOutput, ToolProgress,
    ToolResultKind,
};

use super::{OutputMode, Runtime};

/// A checked sink bounds every serialization before allocating a Python view.
struct Bounded<const LIMIT: usize>(Vec<u8>);

impl<const LIMIT: usize> Write for Bounded<LIMIT> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > LIMIT - self.0.len() {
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
    bounded_to::<{ 64 * 1024 }>(value)
}

fn bounded_to<const LIMIT: usize>(value: &impl Serialize) -> Option<Value> {
    let mut out = Bounded::<LIMIT>(Vec::new());
    serde_json::to_writer(&mut out, value).ok()?;
    serde_json::from_slice(&out.0).ok()
}

/// A shell's captured output replaces the redundant stream tail **before**
/// sizing. Borrow the producer's fields instead of cloning unbounded input.
struct ShellAggregate<'a> {
    fields: &'a [(CborValue, CborValue)],
    capture: &'a CborValue,
}

impl Serialize for ShellAggregate<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut record = serializer.serialize_map(None)?;
        for (key, value) in self.fields {
            match key.as_text() {
                Some("body") => record.serialize_entry(key, self.capture)?,
                Some("data") => (),
                _ => record.serialize_entry(key, value)?,
            }
        }
        record.end()
    }
}

/// Preserve the receipt even if the direct summary repeats enough paths to
/// overflow the full envelope. Bound each borrowed part before copying it.
fn patch_details(data: &CborValue, body: &str) -> Option<Value> {
    let mut receipt = bounded(data)?;
    if body.is_empty() || receipt.get("body").is_some() {
        return Some(receipt);
    }
    if let Some(text) = bounded(&body) {
        receipt["body"] = text;
        if let Some(complete) = bounded(&receipt) {
            return Some(complete);
        }
    }
    receipt["body"] = json!("Patch diagnostic omitted at the result size limit.");
    bounded(&receipt)
}

fn machine(value: &CborValue, mode: OutputMode) -> Option<Value> {
    if mode == OutputMode::Shell {
        // A 15 KiB native shell capture can expand sixfold when JSON escapes
        // control bytes. Even the error reply (plus its 64 KiB message) fits
        // the worker's 200 KiB frame.
        const SHELL_LIMIT: usize = 128 * 1024;
        if let CborValue::Map(fields) = value
            && tau_proto::cbor_field(value, "kind").and_then(CborValue::as_text)
                == Some("tool_output")
            && let Some(capture @ CborValue::Text(_)) = tau_proto::cbor_field(value, "data")
                .and_then(|d| tau_proto::cbor_field(d, "captured_output"))
        {
            return bounded_to::<SHELL_LIMIT>(&ShellAggregate { fields, capture });
        }
        return bounded_to::<SHELL_LIMIT>(value);
    }
    if mode == OutputMode::Patch
        && tau_proto::cbor_field(value, "kind").and_then(CborValue::as_text) == Some("tool_output")
        && let Some(data) = tau_proto::cbor_field(value, "data")
        && (tau_proto::cbor_field(data, "partial_changes").is_some()
            || tau_proto::cbor_field(data, "path").is_some())
        && let Some(body) = tau_proto::cbor_field(value, "body").and_then(CborValue::as_text)
    {
        return patch_details(data, body);
    }
    let raw = bounded(value)?;
    if let Ok(output) = ToolOutput::from_cbor(value) {
        return match output.machine_data() {
            Some(data) => bounded(data),
            None if mode == OutputMode::RenderedText => {
                bounded(&tau_proto::ToolResponse::from_cbor(value).render())
            }
            None => Some(json!(output.body_text())),
        };
    }
    Some(raw)
}

fn source(event: &Event) -> Option<(&ToolCallId, bool)> {
    match event {
        // Display-only reports must not wake a select or occupy its event
        // buffer.
        Event::ToolProgress(p) if selected_progress(p).is_some() => Some((&p.call_id, false)),
        Event::ProviderToolResult(r) if r.kind == ToolResultKind::Final => Some((&r.call_id, true)),
        Event::ProviderToolError(e) => Some((&e.call_id, true)),
        Event::ToolCancelled(c) => Some((&c.call_id, true)),
        _ => None,
    }
}

/// Borrow only the machine fields, so UI data never counts toward the VM
/// budget.
#[derive(Serialize)]
struct SelectedProgress<'a> {
    call_id: &'a ToolCallId,
    tool_name: &'a ToolName,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    progress: Option<&'a ProgressUpdate>,
}

fn selected_progress(p: &ToolProgress) -> Option<SelectedProgress<'_>> {
    let message = p.message.as_deref().filter(|message| !message.is_empty());
    let progress = p
        .progress
        .as_ref()
        .filter(|progress| progress.current.is_some() || progress.total.is_some());
    if message.is_none() && progress.is_none() {
        return None;
    }
    Some(SelectedProgress {
        call_id: &p.call_id,
        tool_name: &p.tool_name,
        message,
        progress,
    })
}

/// Even when updates were discarded, a differential terminal alone cannot
/// satisfy wait/select. Check the committed value (including replacements)
/// and don't try to reconstruct an aggregate from delivery history.
fn missing_shell_capture(value: &CborValue, streamed: bool) -> bool {
    let truncated = tau_proto::cbor_field(value, "output_retention")
        .and_then(|r| tau_proto::cbor_field(r, "omission"))
        .is_some_and(|o| !matches!(o, CborValue::Null));
    (streamed || truncated)
        && tau_proto::cbor_field(value, "data")
            .and_then(|d| tau_proto::cbor_field(d, "captured_output"))
            .and_then(CborValue::as_text)
            .is_none()
}

fn project(event: &Event, source: super::RoutedSource) -> Option<Value> {
    let shell = source.output == OutputMode::Shell;
    Some(match event {
        Event::ProviderToolResult(r)
            if shell && missing_shell_capture(&r.result, source.next_sequence != 0) =>
        {
            json!({"error": "missing aggregate shell output"})
        }
        // An explicit output's body after updates is only the unreported tail.
        // The selected aggregate belongs in data, including on replacements.
        Event::ProviderToolResult(r)
            if source.output == OutputMode::Ordered
                && source.next_sequence != 0
                && tau_proto::cbor_field(&r.result, "kind").and_then(CborValue::as_text)
                    == Some("tool_output")
                && matches!(
                    tau_proto::cbor_field(&r.result, "data"),
                    None | Some(CborValue::Null)
                ) =>
        {
            json!({"error": "missing aggregate tool output"})
        }
        Event::ProviderToolResult(r) => {
            let mode = if source.output == OutputMode::Patch {
                OutputMode::Ordinary
            } else {
                source.output
            };
            json!({"result": machine(&r.result, mode)?})
        }
        Event::ProviderToolError(e) => {
            let mode = if source.output == OutputMode::RenderedText {
                OutputMode::Ordinary
            } else {
                source.output
            };
            json!({"error":bounded(&e.message)?,"details": e.details.as_ref().map(|v| machine(v, mode)).unwrap_or(Some(Value::Null))?})
        }
        Event::ToolCancelled(_) => json!({"cancelled":true}),
        Event::ToolProgress(p) => json!({"update": bounded(&selected_progress(p)?)?}),
        _ => return None,
    })
}

impl Runtime {
    /// Accept only a current routed producer's size-checked report. Nested
    /// calls have no provider declaration and never enter the transcript output
    /// lane.
    pub(crate) fn observe_ordered_output(&mut self, report: &tau_proto::ToolOutputReport) -> bool {
        for vm in self.vms.values_mut() {
            let Some(source) = vm.calls.get_mut(&report.call_id) else {
                continue;
            };
            if matches!(source.output, OutputMode::Shell | OutputMode::Ordered)
                && report.sequence == source.next_sequence
                && source.stream_bytes.saturating_add(report.text.len())
                    <= tau_proto::MAX_TOOL_OUTPUT_LIVE_BYTES
                && (!report.text.is_empty() || report.omitted_bytes != 0)
            {
                source.next_sequence += 1;
                source.stream_bytes += report.text.len();
                if vm.events.wants(source.handle, false) {
                    let update = json!({"update": {
                        "text": report.text,
                        "sequence": report.sequence,
                        "omitted_bytes": report.omitted_bytes,
                    }});
                    vm.events.arrive(source.handle, Some(update), false);
                }
            }
            return true;
        }
        false
    }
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
            if vm.events.wants(handle, terminal) {
                vm.events.arrive(handle, project(event, source), terminal);
            }
            break;
        }
    }
}
