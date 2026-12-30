//! Compare an independent terminal witness with the actual finished report.
//! Shape only: no raw sidecar decoding, and no retry or replay authority.

use serde_json::Value;
use tau_proto::{ContentPart, ContextItem, ContextRole, MessagePhase, ToolType};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
    Assistant {
        phase: Option<MessagePhase>,
        empty: bool,
    },
    MissingAssistantText,
    Reasoning,
    Function,
    Custom,
    Compaction,
    Opaque,
}

/// None means the terminal cannot independently establish replay expectations.
fn wire_shape(item: &Value) -> Option<Shape> {
    if item
        .get("status")
        .is_some_and(|status| status != "completed")
    {
        return None;
    }
    match item["type"].as_str()? {
        "message" if item["role"] == "assistant" => assistant_shape(item),
        "message" => None,
        "reasoning" => Some(Shape::Reasoning),
        "function_call" if item["name"].is_string() && item["arguments"].is_string() => {
            Some(Shape::Function)
        }
        "custom_tool_call" if item["name"].is_string() && item["input"].is_string() => {
            Some(Shape::Custom)
        }
        "function_call" | "custom_tool_call" | "" => None,
        "compaction" => Some(Shape::Compaction),
        _ => Some(Shape::Opaque),
    }
}

fn assistant_shape(item: &Value) -> Option<Shape> {
    let parts = item["content"].as_array()?;
    if parts.is_empty() {
        return None;
    }
    let mut unfamiliar = false;
    let mut empty = true;
    for part in parts {
        match part["type"].as_str()? {
            "output_text" | "text" => empty &= part["text"].as_str()?.is_empty(),
            _ => unfamiliar = true,
        }
    }
    if unfamiliar && empty {
        return Some(Shape::Opaque);
    }
    let phase = match item.get("phase") {
        Some(value) => match value.as_str()? {
            "commentary" => Some(MessagePhase::Commentary),
            "partial_answer" => Some(MessagePhase::PartialAnswer),
            "final_answer" => Some(MessagePhase::FinalAnswer),
            _ => None,
        },
        None => None,
    };
    Some(Shape::Assistant { phase, empty })
}

fn report_shape(item: &ContextItem) -> Option<Shape> {
    match item {
        ContextItem::Message(message) if message.role == ContextRole::Assistant => {
            let mut texts = message
                .content
                .iter()
                .filter_map(|part| match part {
                    ContentPart::Text { text } => Some(text),
                    _ => None,
                })
                .peekable();
            if texts.peek().is_none() {
                return Some(Shape::MissingAssistantText);
            }
            Some(Shape::Assistant {
                phase: message.phase,
                empty: texts.all(String::is_empty),
            })
        }
        ContextItem::ToolCall(call) => Some(match call.tool_type {
            ToolType::Function => Shape::Function,
            ToolType::Custom => Shape::Custom,
        }),
        ContextItem::Reasoning(_) => Some(Shape::Reasoning),
        ContextItem::Compaction(_) => Some(Shape::Compaction),
        ContextItem::UnknownProviderItem(_) => Some(Shape::Opaque),
        _ => None,
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Mismatch {
    /// Original terminal output position.
    index: usize,
    /// Supported item the terminal says should be present.
    expected: Shape,
    /// Next replay item, or the end of the report.
    actual: Option<Shape>,
}

fn first_mismatch(output: &[Value], items: &[ContextItem]) -> Option<Mismatch> {
    let mut reported = items
        .iter()
        .filter(|item| !matches!(item, ContextItem::ReasoningText(_)));
    let mut mismatch = None;
    for (index, item) in output.iter().enumerate() {
        // Summary-only reasoning has no opaque replay companion.
        if item["type"] == "reasoning" && !item["encrypted_content"].is_string() {
            continue;
        }
        let expected = wire_shape(item)?;
        let actual = match reported.next() {
            Some(item) => Some(report_shape(item)?),
            None => None,
        };
        if actual != Some(expected) && mismatch.is_none() {
            mismatch = Some(Mismatch {
                index,
                expected,
                actual,
            });
        }
    }
    // A shorter terminal may omit any slot, not just a trailing suffix.
    if reported.next().is_some() {
        return None;
    }
    mismatch
}

/// Emit at most one content-free warning, even with raw capture disabled.
pub(super) fn check(
    response: &tau_proto::ProviderResponseFinishedReport,
    capture: &crate::CodexDebugCapture,
) {
    if response.error.is_none()
        && let Some(event) = &capture.terminal_event
        && matches!(
            event["type"].as_str(),
            Some("response.completed" | "response.done")
        )
        && let Some(output) = event["response"]["output"].as_array()
        && let Some(mismatch) = first_mismatch(output, &response.output_items)
    {
        tracing::warn!(
            target: crate::LOG_TARGET,
            agent_prompt_id = %response.agent_prompt_id,
            attempt = response.provider_attempt.get(),
            dispatch = capture.wire_dispatch_index,
            source = "terminal",
            index = mismatch.index,
            expected = ?mismatch.expected,
            actual = ?mismatch.actual,
            wire_items = output.len(),
            report_items = response.output_items.len(),
            "provider_output_mismatch",
        );
    }
}

#[cfg(test)]
mod tests;
