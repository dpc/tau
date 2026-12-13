//! Frame before forwarding: upstream status, error data and vendor extensions
//! never become a pass-through diagnostics channel.
use std::time::{Duration, Instant};

use serde_json::Value;
use tau_client::socket::Stream;

use super::http::write;
use super::meter::{Outcome, Ticket, Usage};
use super::{Model, Wire};

mod responses;

const MAX_EVENT: usize = 1024 * 1024;
#[derive(Default)]
struct Events {
    /// Partial physical line across arbitrary transport boundaries.
    line: Vec<u8>,
    /// Optional Responses event name, checked against the JSON type.
    name: Option<Vec<u8>>,
    /// Joined SSE data fields.
    data: Vec<u8>,
    /// Bytes since the last event boundary.
    size: usize,
    /// A single choice finished; only usage may follow.
    finished: bool,
}
struct Frame {
    /// An event name supplied by the upstream, if present.
    name: Option<Vec<u8>>,
    /// Complete joined SSE payload.
    data: Vec<u8>,
}
impl Events {
    fn push(&mut self, bytes: &[u8]) -> Result<Option<Frame>, ()> {
        self.size += bytes.len();
        if self.size > MAX_EVENT {
            return Err(());
        }
        self.line.extend_from_slice(bytes);
        if !self.line.ends_with(b"\n") {
            return Ok(None);
        }
        self.line.pop();
        if self.line.ends_with(b"\r") {
            self.line.pop();
        }
        if self.line.is_empty() {
            self.size = 0;
            let name = self.name.take();
            return Ok((!self.data.is_empty()).then(|| Frame {
                name,
                data: std::mem::take(&mut self.data),
            }));
        }
        if let Some(value) = self.line.strip_prefix(b"data:") {
            if !self.data.is_empty() {
                self.data.push(b'\n');
            }
            self.data
                .extend_from_slice(value.strip_prefix(b" ").unwrap_or(value));
        } else if let Some(name) = self.line.strip_prefix(b"event:") {
            if self.name.is_some() {
                return Err(());
            }
            self.name = Some(name.strip_prefix(b" ").unwrap_or(name).to_vec());
        } else if !self.line.starts_with(b":") {
            return Err(());
        }
        self.line.clear();
        Ok(None)
    }
    fn chat(
        &mut self,
        frame: Frame,
        ticket: &mut Ticket,
        model: &Model,
    ) -> Option<(Vec<u8>, bool)> {
        if frame.name.is_some() {
            return None;
        }
        let data = frame.data.as_slice();
        if data == b"[DONE]" {
            return self.finished.then(|| (chunk(None, data), true));
        }
        let mut event: Value = serde_json::from_slice(data).ok()?;
        if !event["error"].is_null() {
            return None;
        }
        project(
            &mut event,
            &["id", "object", "model"],
            &["created"],
            &["choices", "usage"],
        )?;
        let choices = event["choices"].as_array_mut()?;
        match choices.as_mut_slice() {
            [] => {}
            [choice] if !self.finished => {
                self.finished = delta(choice, ticket)?;
            }
            _ => return None,
        }
        if !event["usage"].is_null() {
            // Only a terminal sample can release the unused reservation.
            if self.finished {
                ticket.usage = Usage::parse(&event["usage"], &model.settings);
            }
            let usage = &mut event["usage"];
            project(
                usage,
                &[],
                &["prompt_tokens", "completion_tokens", "total_tokens"],
                &["prompt_tokens_details", "completion_tokens_details"],
            )?;
            for (details, field) in [
                ("prompt_tokens_details", "cached_tokens"),
                ("completion_tokens_details", "reasoning_tokens"),
            ] {
                if !usage[details].is_null() {
                    project(&mut usage[details], &[], &[field], &[])?;
                }
            }
        }
        Some((chunk(None, &serde_json::to_vec(&event).ok()?), false))
    }
}
/// Each nested field must be projected in turn by its caller.
fn project(v: &mut Value, text: &[&str], numbers: &[&str], nested: &[&str]) -> Option<()> {
    let object = v.as_object_mut()?;
    object.retain(|key, _| {
        [text, numbers, nested]
            .iter()
            .any(|keys| keys.contains(&key.as_str()))
    });
    for (key, value) in object {
        if value.is_null() || nested.contains(&key.as_str()) {
            continue;
        }
        if text.contains(&key.as_str()) {
            value.as_str()?;
        } else {
            value.as_u64()?;
        }
    }
    Some(())
}
fn delta(choice: &mut Value, ticket: &mut Ticket) -> Option<bool> {
    if choice.get("index").is_some_and(|i| i != 0) || !choice["error"].is_null() {
        return None;
    }
    project(choice, &["finish_reason"], &["index"], &["delta"])?;
    let finished = match &choice["finish_reason"] {
        Value::Null => false,
        v if matches!(
            v.as_str(),
            Some("stop" | "length" | "tool_calls" | "content_filter")
        ) =>
        {
            true
        }
        _ => return None,
    };
    let d = &mut choice["delta"];
    project(
        d,
        &[
            "role",
            "content",
            "reasoning_content",
            "reasoning",
            "thinking",
            "refusal",
        ],
        &[],
        &["tool_calls"],
    )?;
    if !d["tool_calls"].is_null() {
        for call in d["tool_calls"].as_array_mut()? {
            project(call, &["id", "type"], &["index"], &["function"])?;
            if call.get("type").is_some_and(|t| t != "function") {
                return None;
            }
            project(&mut call["function"], &["name", "arguments"], &[], &[])?;
        }
    }
    if ticket.first.is_none()
        && (d["tool_calls"].as_array().is_some_and(|a| !a.is_empty())
            || [
                "content",
                "reasoning_content",
                "reasoning",
                "thinking",
                "refusal",
            ]
            .iter()
            .any(|key| d[*key].as_str().is_some_and(|s| !s.is_empty())))
    {
        ticket.first = Some(Instant::now());
    }
    Some(finished)
}
fn chunk(name: Option<&str>, data: &[u8]) -> Vec<u8> {
    let prefix = name
        .map(|name| format!("event: {name}\n"))
        .unwrap_or_default();
    let mut frame = format!("{:x}\r\n{prefix}data: ", prefix.len() + data.len() + 8).into_bytes();
    frame.extend_from_slice(data);
    frame.extend_from_slice(b"\n\n\r\n");
    frame
}
pub(super) async fn relay(
    socket: &Stream,
    mut response: reqwest::Response,
    model: &Model,
    ticket: &mut Ticket,
    idle: Duration,
    wire: Wire,
) -> Outcome {
    let header=b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
    if write(socket, header.to_vec()).await.is_err() {
        return Outcome::Canceled;
    }
    let mut events = Events::default();
    while let Ok(Ok(Some(bytes))) = tokio::time::timeout(idle, response.chunk()).await {
        for line in bytes.split_inclusive(|b| *b == b'\n') {
            let data = match events.push(line) {
                Ok(Some(data)) => data,
                Ok(None) => continue,
                Err(()) => return Outcome::Failed,
            };
            let projected = match wire {
                Wire::Responses => responses::event(data, ticket, model),
                Wire::Chat => events.chat(data, ticket, model),
            };
            let Some((mut frame, terminal)) = projected else {
                return Outcome::Failed;
            };
            if terminal {
                frame.extend_from_slice(b"0\r\n\r\n");
            }
            if write(socket, frame).await.is_err() {
                return Outcome::Canceled;
            }
            if terminal {
                return Outcome::Completed;
            }
        }
    }
    Outcome::Failed
}
