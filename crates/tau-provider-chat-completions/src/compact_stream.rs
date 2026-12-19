use serde_json::Value;

use super::{LlmError, OutputItemAccumulator, StreamState};

/// Independent channel budgets left after lowering retained fragments.
#[derive(Clone, Copy, Debug)]
pub(super) struct RemainingOutput {
    /// Assistant narrative bytes.
    pub(super) narrative: u64,
    /// Private reasoning bytes.
    pub(super) reasoning: u64,
}

impl RemainingOutput {
    pub(super) fn new(limit: u64) -> Self {
        Self {
            narrative: limit,
            reasoning: limit,
        }
    }

    pub(super) fn retain(&mut self, narrative: usize, reasoning: usize) -> Result<(), LlmError> {
        self.narrative = self
            .narrative
            .checked_sub(narrative as u64)
            .ok_or_else(output_limit_error)?;
        self.reasoning = self
            .reasoning
            .checked_sub(reasoning as u64)
            .ok_or_else(output_limit_error)?;
        Ok(())
    }
}

/// Compact-only validator for the exact Chat Completions summary event
/// language.
///
/// Ordinary inference deliberately accepts a wider compatibility language. This
/// validator observes original provider events before that lossy parser and
/// releases no final output until the complete compact response has passed
/// validation.
pub(super) struct CompactStreamValidator {
    /// Remaining per-channel limits.
    pub(super) limits: RemainingOutput,
    /// Whether the one required `stop` terminal has been observed.
    completed: bool,
}

impl CompactStreamValidator {
    /// Start validation with the selected local-summary byte limit.
    pub(super) fn new(limits: RemainingOutput) -> Self {
        Self {
            limits,
            completed: false,
        }
    }

    /// Reject a narrative or reasoning delta that would cross the selected
    /// per-channel limit before the ordinary parser appends it.
    pub(super) fn check_append(
        limit: u64,
        current_bytes: usize,
        delta_bytes: usize,
    ) -> Result<(), LlmError> {
        if limit < current_bytes.saturating_add(delta_bytes) as u64 {
            return Err(output_limit_error());
        }
        Ok(())
    }

    /// Validate one original streamed provider event before compatibility
    /// parsing.
    pub(super) fn observe(&mut self, event: &Value) -> Result<(), LlmError> {
        let Some(object) = event.as_object() else {
            return Err(invalid("summary compactor returned a non-object event"));
        };
        if object.get("error").is_some_and(|error| !error.is_null()) {
            if !error_choices_are_content_free(object.get("choices")) {
                return Err(invalid(
                    "summary compactor returned mixed error and semantic output",
                ));
            }
            return Ok(());
        }
        let Some(choices) = object.get("choices") else {
            return Ok(());
        };
        let Some(choices) = choices.as_array() else {
            return Err(invalid("summary compactor returned invalid choices"));
        };
        if choices.is_empty() {
            return Ok(());
        }
        if choices.len() != 1 || self.completed {
            return Err(invalid(
                "summary compactor returned mixed or post-terminal output",
            ));
        }
        let Some(choice) = choices[0].as_object() else {
            return Err(invalid("summary compactor returned an invalid choice"));
        };
        if choice.get("index").and_then(Value::as_u64) != Some(0) {
            return Err(invalid(
                "summary compactor returned an invalid choice index",
            ));
        }
        let finish_reason = choice.get("finish_reason");
        let Some(delta) = choice.get("delta").and_then(Value::as_object) else {
            return Err(invalid("summary compactor returned an invalid delta"));
        };
        if let Some(error) = unsupported_semantic_output(delta) {
            return Err(error);
        }
        if delta
            .get("role")
            .is_some_and(|role| role.as_str() != Some("assistant"))
        {
            return Err(invalid("summary compactor returned an invalid role"));
        }
        for field in ["content", "reasoning", "reasoning_content", "thinking"] {
            if delta
                .get(field)
                .is_some_and(|value| !value.is_null() && !value.is_string())
            {
                return Err(invalid(
                    "summary compactor returned invalid narrative or reasoning",
                ));
            }
        }
        match finish_reason {
            None | Some(Value::Null) => {}
            Some(Value::String(reason)) if reason == "stop" || reason == "length" => {
                self.completed = true
            }
            Some(_) => {
                return Err(invalid(
                    "summary compactor did not produce the required stop terminal",
                ));
            }
        }
        Ok(())
    }

    /// Validate the complete parsed projection and release it to the attempt
    /// result.
    pub(super) fn finish(self, state: &StreamState) -> Result<(), LlmError> {
        if !self.completed {
            return Err(invalid(
                "summary compactor did not produce the required stop terminal",
            ));
        }
        let mut narrative_count = 0_usize;
        let mut remaining = self.limits;
        for item in &state.output_items {
            match item {
                OutputItemAccumulator::Message(text) => {
                    narrative_count = narrative_count.saturating_add(1);
                    remaining.retain(text.len(), 0)?;
                }
                OutputItemAccumulator::Reasoning(text) => remaining.retain(0, text.len())?,
                OutputItemAccumulator::ToolCall(_) => {
                    return Err(invalid("summary compactor returned a tool call"));
                }
            }
        }
        if 1 < narrative_count {
            return Err(invalid(
                "summary compactor returned multiple narrative messages",
            ));
        }
        Ok(())
    }
}

/// Diagnose the rejected fields without copying any provider text, object keys,
/// or nested values into the terminal error.
fn unsupported_semantic_output(delta: &serde_json::Map<String, Value>) -> Option<LlmError> {
    let fields: Vec<_> = ["tool_calls", "function_call", "refusal"]
        .into_iter()
        .filter_map(|key| {
            let shape = match delta.get(key)? {
                Value::Null => return None,
                Value::Bool(_) => "boolean".to_owned(),
                Value::Number(_) => "number".to_owned(),
                Value::String(text) => format!("string, {} bytes", text.len()),
                Value::Array(items) => format!("array, {} items", items.len()),
                Value::Object(fields) => format!("object, {} keys", fields.len()),
            };
            Some(format!("{key} ({shape})"))
        })
        .collect();
    if fields.is_empty() {
        return None;
    }
    Some(LlmError::InvalidCompaction(format!(
        "summary compactor returned unsupported semantic output: {}",
        fields.join("; ")
    )))
}

/// Accept only the documented content-free choice envelope on provider errors.
fn error_choices_are_content_free(choices: Option<&Value>) -> bool {
    let Some(choices) = choices else {
        return true;
    };
    let Some(choices) = choices.as_array() else {
        return false;
    };
    if choices.is_empty() {
        return true;
    }
    if choices.len() != 1 {
        return false;
    }
    let Some(choice) = choices[0].as_object() else {
        return false;
    };
    const ERROR_CHOICE_FIELDS: &[&str] = &[
        "delta",
        "error",
        "finish_reason",
        "index",
        "native_finish_reason",
    ];
    if choice
        .keys()
        .any(|field| !ERROR_CHOICE_FIELDS.contains(&field.as_str()))
        || choice.get("index").and_then(Value::as_u64) != Some(0)
        || ["finish_reason", "native_finish_reason"]
            .iter()
            .any(|field| {
                choice
                    .get(*field)
                    .is_some_and(|value| !value.is_null() && !value.is_string())
            })
        || choice
            .get("error")
            .is_some_and(|value| !value.is_null() && !value.is_object())
    {
        return false;
    }
    let Some(delta) = choice.get("delta").and_then(Value::as_object) else {
        return false;
    };
    delta.iter().all(|(field, value)| match field.as_str() {
        "content" => value.is_null() || value.as_str() == Some(""),
        "role" => value.as_str() == Some("assistant"),
        _ => false,
    })
}

/// Construct a deterministic compact-shape rejection.
fn invalid(message: &str) -> LlmError {
    LlmError::InvalidCompaction(message.to_owned())
}

/// Construct the shared incremental and final per-channel limit rejection.
fn output_limit_error() -> LlmError {
    invalid("summary compactor narrative or reasoning exceeds its byte limit")
}
