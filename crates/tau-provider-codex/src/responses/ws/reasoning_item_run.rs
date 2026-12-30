use serde_json::Value;

use crate::common::{LlmError, OutputItemAccumulator, StreamState};
use crate::responses::{
    is_responses_assistant_message, parse_output_index, tool_type_from_output_item,
};

/// Bound runs of reasoning-only completions independently of their byte size.
pub(super) const MAX_REASONING_ITEM_RUN: usize = 256;

/// Tracks completed reasoning events between new assistant or client-tool
/// items.
#[derive(Default)]
pub(super) struct ReasoningItemRun {
    /// Completed reasoning events since the last new material completion.
    count: usize,
    /// Output slots that already reset the run; never longer than parser slots.
    completed_progress_slots: Vec<bool>,
}

impl ReasoningItemRun {
    /// Observe an accepted event without granting replay or completion
    /// authority.
    pub(super) fn observe(&mut self, state: &StreamState, event: &Value) -> Result<(), LlmError> {
        if event["type"] != "response.output_item.done" {
            return Ok(());
        }
        let item = &event["item"];
        match item["type"].as_str() {
            Some("reasoning") => {
                self.count += 1;
                if self.count > MAX_REASONING_ITEM_RUN {
                    return Err(LlmError::ReasoningItemRunLimit);
                }
            }
            Some("message" | "function_call" | "custom_tool_call") => {
                if let Ok(index) = parse_output_index(event)
                    && let Some(slot) = state.output_items.get(index)
                    && is_material_completion(slot, item)
                {
                    if index >= self.completed_progress_slots.len() {
                        self.completed_progress_slots.resize(index + 1, false);
                    }
                    if !self.completed_progress_slots[index] {
                        self.completed_progress_slots[index] = true;
                        self.count = 0;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn is_material_completion(slot: &OutputItemAccumulator, item: &Value) -> bool {
    match slot {
        OutputItemAccumulator::Message(message) => {
            !message.text.is_empty() && is_responses_assistant_message(item)
        }
        OutputItemAccumulator::ToolCall(_) => {
            tool_type_from_output_item(item).is_some() && slot.materializes_context_item()
        }
        _ => false,
    }
}
