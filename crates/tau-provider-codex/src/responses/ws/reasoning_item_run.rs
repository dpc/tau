use serde_json::Value;
use tau_proto::ToolType;

use crate::common::{LlmError, OutputItemAccumulator, StreamState, ToolPhase};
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
    /// Apply an event, then check the run if enabled and the parser accepted
    /// it.
    pub(super) fn apply_event<T>(
        run: Option<&mut Self>,
        state: &mut StreamState,
        event: &Value,
        apply: impl FnOnce(&mut StreamState) -> Result<T, LlmError>,
    ) -> Result<T, LlmError> {
        // An accepted duplicate cannot change finalized input. Check before
        // applying so a new tool at a reused index is still evaluated.
        let repeats_function_completion = run.is_some()
            && event["type"] == "response.output_item.done"
            && event["item"]["type"] == "function_call"
            && matches!(
                parse_output_index(event).ok().and_then(|index| state.output_items.get(index)),
                Some(OutputItemAccumulator::ToolCall(call)) if call.phase == ToolPhase::ItemDone
            );
        let application = apply(state)?;
        if let Some(run) = run {
            run.observe(state, event, repeats_function_completion)?;
        }
        Ok(application)
    }

    /// Observe an accepted event without granting replay or completion
    /// authority.
    fn observe(
        &mut self,
        state: &StreamState,
        event: &Value,
        repeats_function_completion: bool,
    ) -> Result<(), LlmError> {
        if repeats_function_completion || event["type"] != "response.output_item.done" {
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
                    && !self
                        .completed_progress_slots
                        .get(index)
                        .copied()
                        .unwrap_or(false)
                    && let Some(slot) = state.output_items.get(index)
                    && is_material_completion(slot, item)
                {
                    if index >= self.completed_progress_slots.len() {
                        self.completed_progress_slots.resize(index + 1, false);
                    }
                    self.completed_progress_slots[index] = true;
                    self.count = 0;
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
        OutputItemAccumulator::ToolCall(call) => {
            tool_type_from_output_item(item).is_some()
                && slot.materializes_context_item()
                && (call.tool_type != ToolType::Function
                    || serde_json::from_str::<Value>(&call.arguments_json).is_ok())
        }
        _ => false,
    }
}
