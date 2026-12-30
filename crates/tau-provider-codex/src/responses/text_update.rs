//! Plan the same part edit for retained-state admission and stream mutation.

use std::ops::Range;

use super::{
    IndexedStreamUpdate, LlmError, OutputItemAccumulator, StreamState,
    output_item_retained_payload_bytes,
};

/// Bound sparse metadata and the cost of moving boundaries on corrections.
const MAX_BOUNDARIES: usize = 1024;

/// One replacement in the concatenated assistant text.
pub(super) struct TextUpdate<'a> {
    /// Aggregate UTF-8 range to replace, empty for deltas.
    range: Range<usize>,
    /// Incoming delta or part snapshot.
    text: &'a str,
    /// First boundary after this part, before insertion.
    next: usize,
    /// New sparse boundary if this is the first event for the part.
    insert: Option<u64>,
    /// An unindexed done snapshot replaces the entire message.
    reset: bool,
    /// Projected visible bytes.
    pub(super) text_bytes: u64,
    /// Projected slot payload including boundaries and sidecars.
    pub(super) payload_bytes: u64,
}

impl<'a> TextUpdate<'a> {
    /// Locate a part without allocating according to a provider-supplied index.
    pub(super) fn parse(
        old: Option<&OutputItemAccumulator>,
        event: &'a serde_json::Value,
        update: IndexedStreamUpdate,
    ) -> Result<Option<Self>, LlmError> {
        let delta = update == IndexedStreamUpdate::OutputTextDelta;
        let Some(text) = event[if delta { "delta" } else { "text" }].as_str() else {
            return Ok(None);
        };
        let (len, starts, payload) = match old {
            Some(item @ OutputItemAccumulator::Message(message)) => (
                message.text.len(),
                message.part_starts.as_slice(),
                output_item_retained_payload_bytes(item),
            ),
            _ => (0, &[][..], 0),
        };
        let index = match event.get("content_index") {
            None => None,
            // A completed item already reconciled its parts. A late
            // duplicate must not append a part to that authoritative text.
            Some(_) if matches!(old, Some(OutputItemAccumulator::Message(message)) if message.completed_text_part) =>
            {
                return Ok(None);
            }
            Some(value) => Some(
                value
                    .as_u64()
                    .ok_or_else(|| LlmError::InvalidResponse("invalid content_index".to_owned()))?,
            ),
        };
        let reset = !delta && index.is_none();

        let next = starts.partition_point(|&(i, _)| i <= index.unwrap_or(u64::MAX));
        let end = starts.get(next).map_or(len, |&(_, offset)| offset);
        let previous = next.checked_sub(1).map(|i| starts[i]).unwrap_or((0, 0));
        let insert = index.filter(|&i| previous.0 != i);
        let start = if delta || insert.is_some() {
            end
        } else if reset {
            0
        } else {
            previous.1
        };
        let count = if reset {
            0
        } else {
            starts.len() + usize::from(insert.is_some())
        };
        if MAX_BOUNDARIES < count {
            return Err(LlmError::ResponseResourceLimit);
        }
        let text_bytes = (len - (end - start)) as u64 + text.len() as u64;
        let payload_bytes = payload - len as u64 - std::mem::size_of_val(starts) as u64
            + text_bytes
            + (count * std::mem::size_of::<(u64, usize)>()) as u64;
        Ok(Some(Self {
            range: start..end,
            text,
            next,
            insert,
            reset,
            text_bytes,
            payload_bytes,
        }))
    }

    /// Check repetition against the aggregate, retaining the in-place append
    /// path for deltas and suffixes supplied only by a done snapshot.
    pub(super) fn apply(self, state: &mut StreamState, slot: usize) -> Result<(), LlmError> {
        let current = match state.output_items.get(slot) {
            Some(OutputItemAccumulator::Message(message)) => message.text.as_str(),
            _ => "",
        };
        let old_part = &current[self.range.clone()];
        if self.range.end == current.len()
            && let Some(delta) = self.text.strip_prefix(old_part)
        {
            state.check_message_delta(slot, delta)?;
            state.append_message_delta_at(slot, delta);
        } else if self.text != old_part {
            let mut aggregate = current.to_owned();
            aggregate.replace_range(self.range.clone(), self.text);
            state.check_message_snapshot(slot, &aggregate)?;
            state.set_message_text_at(slot, &aggregate);
        }
        let starts = &mut state.message_at_mut(slot).part_starts;
        if self.reset {
            *starts = Vec::new();
        } else {
            for (_, offset) in &mut starts[self.next..] {
                *offset = *offset - self.range.len() + self.text.len();
            }
            if let Some(index) = self.insert {
                starts.insert(self.next, (index, self.range.start));
            }
        }
        Ok(())
    }
}
