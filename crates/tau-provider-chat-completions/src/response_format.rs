//! Per-inference structured output on explicitly compatible Chat routes.

use serde_json::{Value, json};

use super::AttemptCompat;

/// Constrain only the first, tool-free inference for the requesting UI input.
pub(super) fn for_prompt(
    compat: &AttemptCompat,
    prompt: &tau_proto::AgentPromptCreated,
) -> Option<Value> {
    if !compat.json_schema
        || !prompt.operation.is_inference()
        || prompt.ctx_id.is_none()
        || !prompt.tools.is_empty()
        || prompt.tools_ref.is_some()
        || !prompt.hosted_tools.is_empty()
        || prompt.tool_choice != tau_proto::ToolChoice::Auto
    {
        return None;
    }
    let schema = prompt.response_schema.as_deref()?;
    supported(schema, 0).then(|| {
        json!({
            "type": "json_schema",
            "json_schema": {"name": "tau_final", "schema": schema}
        })
    })
}

// Conservative intersection with Renference's grammar. Avoid inferred types,
// partial unions, unresolved references and its depth-cutoff fallback to Any.
// The client validates every result, even for this subset.
fn supported(schema: &Value, depth: usize) -> bool {
    let Some(object) = schema.as_object() else {
        return false;
    };
    if depth >= 16 {
        return false;
    }
    // Exact literals bypass sibling assertions on Renference, and its
    // decoder keeps at most 16 live alternatives with a shared prefix.
    if object.contains_key("const") || object.contains_key("enum") {
        let literal = if object.contains_key("const") {
            "const"
        } else {
            "enum"
        };
        return object
            .keys()
            .all(|key| key == literal || matches!(key.as_str(), "title" | "description"))
            && (literal == "const"
                || schema["enum"]
                    .as_array()
                    .is_some_and(|items| (1..=16).contains(&items.len())));
    }
    if !schema["type"].is_string() {
        return false;
    }
    object.iter().all(|(name, value)| match name.as_str() {
        "type" => value.is_string(),
        "title" | "description" | "required" => true,
        "properties" => value
            .as_object()
            .is_some_and(|fields| fields.values().all(|sub| supported(sub, depth + 1))),
        "additionalProperties" if value.is_boolean() => true,
        "additionalProperties" | "items" => supported(value, depth + 1),
        _ => false,
    })
}
