//! Reconcile tool fragments before updating repetition guards or live slots.
//! Admission uses the same borrowed decision, without copying the existing
//! input.

use serde_json::Value;
use tau_proto::{ResponsesToolCallEnvelope, ToolType};

use super::{
    IndexedStreamUpdate, OutputItemEventKind, check_tool_delta, check_tool_snapshot,
    responses_tool_call_envelope, tool_type_from_output_item,
};
use crate::common::{LlmError, OutputItemAccumulator, StreamState, ToolCallAccumulator, ToolPhase};

enum Input<'a> {
    Keep,
    Append(&'a str),
    Replace(&'a str),
}

pub(super) struct ToolUpdate<'a> {
    kind: ToolType,
    /// Newly learned identity fields only.
    item_id: Option<&'a str>,
    call_id: Option<&'a str>,
    name: Option<&'a str>,
    /// Only output items carry a replay envelope.
    envelope: Option<ResponsesToolCallEnvelope>,
    input: Input<'a>,
    phase: ToolPhase,
    /// Notify the hosted action guard once per completed tool.
    complete: bool,
}

fn invalid() -> LlmError {
    LlmError::InvalidResponse("invalid or inconsistent Responses tool fragment".into())
}

fn string<'a>(object: &'a Value, key: &str) -> Result<Option<&'a str>, LlmError> {
    object
        .get(key)
        .map(|v| v.as_str().ok_or_else(invalid))
        .transpose()
}

fn learn<'a>(old: Option<&str>, new: Option<&'a str>) -> Result<Option<&'a str>, LlmError> {
    match (old, new) {
        (Some(a), Some(b)) if a != b => Err(invalid()),
        (Some(_), _) => Ok(None),
        (None, new) => Ok(new),
    }
}

fn previous(slot: Option<&OutputItemAccumulator>) -> Option<&ToolCallAccumulator> {
    match slot {
        Some(OutputItemAccumulator::ToolCall(call)) => Some(call),
        _ => None,
    }
}

impl<'a> ToolUpdate<'a> {
    pub(super) fn parse(
        slot: Option<&OutputItemAccumulator>,
        event: &'a Value,
        update: IndexedStreamUpdate,
    ) -> Result<Option<Self>, LlmError> {
        use IndexedStreamUpdate as U;
        let item = &event["item"];
        let (kind, output) = match update {
            U::ToolDelta(kind) | U::ToolDone(kind) => (kind, None),
            U::OutputItem(_) => {
                let Some(kind) = tool_type_from_output_item(item) else {
                    return Ok(None);
                };
                (kind, Some(item))
            }
            _ => return Ok(None),
        };
        let old = previous(slot);
        if old.is_some_and(|c| c.tool_type != kind) {
            return Err(invalid());
        }
        let event_id = string(event, "item_id")?;
        let output_id = output.map(|i| string(i, "id")).transpose()?.flatten();
        learn(event_id, output_id)?;
        let item_id = learn(
            old.and_then(|c| c.stream_item_id.as_deref()),
            output_id.or(event_id),
        )?;
        let mut next = Self {
            kind,
            item_id,
            call_id: None,
            name: None,
            envelope: None,
            input: Input::Keep,
            phase: old.map_or(ToolPhase::Streaming, |c| c.phase),
            complete: false,
        };
        if let Some(item) = output {
            next.output_fields(
                old,
                item,
                update == U::OutputItem(OutputItemEventKind::Done),
            )?;
        }
        next.reconcile_input(old, output.unwrap_or(event), update)?;
        Ok(Some(next))
    }

    fn output_fields(
        &mut self,
        old: Option<&ToolCallAccumulator>,
        item: &'a Value,
        done: bool,
    ) -> Result<(), LlmError> {
        self.call_id = learn(
            old.map(|c| c.id.as_str()).filter(|v| !v.is_empty()),
            string(item, "call_id")?,
        )?
        .filter(|v| !v.is_empty());
        self.name = learn(
            old.map(|c| c.name.as_str()).filter(|v| !v.is_empty()),
            string(item, "name")?,
        )?
        .filter(|v| !v.is_empty());
        let mut envelope = responses_tool_call_envelope(item);
        if envelope.item_id.is_none() {
            // Only an output item can supply a replay ID, not a stream
            // fragment's correlation ID.
            envelope.item_id = old.and_then(|c| c.responses_envelope.item_id.clone());
        }
        if !old.is_some_and(|c| c.responses_envelope == envelope) {
            self.envelope = Some(envelope);
        }
        if self.phase == ToolPhase::ItemDone {
            if !done || self.name.is_some() || self.call_id.is_some() || self.envelope.is_some() {
                return Err(invalid());
            }
        } else {
            self.complete = done;
        }
        Ok(())
    }

    fn reconcile_input(
        &mut self,
        old: Option<&ToolCallAccumulator>,
        source: &'a Value,
        update: IndexedStreamUpdate,
    ) -> Result<(), LlmError> {
        use IndexedStreamUpdate as U;
        let prior = old.map_or("", |c| c.arguments_json.as_str());
        let key = match self.kind {
            ToolType::Function => "arguments",
            ToolType::Custom => "input",
        };
        match update {
            U::ToolDelta(_) => {
                if self.phase != ToolPhase::Streaming {
                    return Err(invalid());
                }
                self.input = Input::Append(source["delta"].as_str().ok_or_else(invalid)?);
            }
            U::OutputItem(OutputItemEventKind::Added) => {
                if self.phase == ToolPhase::Streaming
                    && prior.is_empty()
                    && let Some(seed) = source[key].as_str()
                {
                    self.input = Input::Replace(seed);
                }
            }
            U::ToolDone(_) | U::OutputItem(OutputItemEventKind::Done) => {
                let final_input = string(source, key)?;
                if final_input.is_none() && matches!(update, U::ToolDone(_)) {
                    return Err(invalid());
                }
                if let Some(input) = final_input {
                    if self.phase == ToolPhase::Streaming {
                        self.input = Input::Replace(input);
                    } else if input != prior {
                        return Err(invalid());
                    }
                }
                if self.complete {
                    self.phase = ToolPhase::ItemDone;
                } else if self.phase == ToolPhase::Streaming {
                    self.phase = ToolPhase::InputDone;
                }
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    pub(super) fn payload_bytes(&self, slot: Option<&OutputItemAccumulator>) -> u64 {
        let old = previous(slot);
        let old_len = old.map_or(0, |c| c.arguments_json.len());
        let len = match self.input {
            Input::Keep => old_len,
            Input::Replace(s) => s.len(),
            Input::Append(s) => old_len.saturating_add(s.len()),
        };
        let empty = ResponsesToolCallEnvelope::default();
        let envelope = self
            .envelope
            .as_ref()
            .or_else(|| old.map(|c| &c.responses_envelope))
            .unwrap_or(&empty);
        let envelope_len = serde_json::to_vec(envelope).map_or(u64::MAX, |v| v.len() as u64);
        envelope_len
            .saturating_add(len as u64)
            .saturating_add(
                self.name
                    .or_else(|| old.map(|c| c.name.as_str()))
                    .map_or(0, str::len) as u64,
            )
            .saturating_add(
                self.call_id
                    .or_else(|| old.map(|c| c.id.as_str()))
                    .map_or(0, str::len) as u64,
            )
            .saturating_add(
                self.item_id
                    .or_else(|| old.and_then(|c| c.stream_item_id.as_deref()))
                    .map_or(0, str::len) as u64,
            )
    }

    pub(super) fn apply(self, state: &mut StreamState, index: usize) -> Result<bool, LlmError> {
        match self.input {
            Input::Append(s) => check_tool_delta(state, index, self.kind, s)?,
            Input::Replace(s) if self.phase != ToolPhase::Streaming => {
                check_tool_snapshot(state, index, self.kind, s)?
            }
            _ => {}
        }
        let changed = self.call_id.is_some()
            || self.name.is_some()
            || self.envelope.is_some()
            || !matches!(self.input, Input::Keep);
        let mut call = state.tool_call_at_mut(index, self.kind);
        call.phase = self.phase;
        if let Some(id) = self.item_id {
            call.stream_item_id = Some(id.into());
        }
        if let Some(id) = self.call_id {
            call.id = id.into();
        }
        if let Some(name) = self.name {
            call.name = name.into();
        }
        if let Some(envelope) = self.envelope {
            call.responses_envelope = envelope;
        }
        match self.input {
            Input::Keep => {}
            Input::Append(s) => call.arguments_json.push_str(s),
            Input::Replace(s) => call.arguments_json = s.into(),
        }
        drop(call);
        if self.complete
            && let Some(OutputItemAccumulator::ToolCall(call)) = state.output_items.get(index)
        {
            state
                .hosted_action_guard
                .complete_local_tool(&call.id, &call.name);
        }
        Ok(changed)
    }
}
