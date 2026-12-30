//! Stateless HTTP Responses on an explicitly compatible Chat export. The
//! client sends full history; Tau never translates a turn or follows an ID.
use serde_json::Value;

use super::Model;
use super::request::{self, only};

fn content(value: &Value, kind: &str) -> bool {
    value.as_array().is_some_and(|parts| {
        !parts.is_empty()
            && parts.iter().all(|p| {
                if kind == "output_text" && p["type"] == "refusal" {
                    return only(p, &["type", "refusal"]) && p["refusal"].is_string();
                }
                (only(p, &["type", "text"])
                    || (kind == "output_text"
                        && only(p, &["type", "text", "annotations"])
                        && p["annotations"].as_array().is_some_and(Vec::is_empty)))
                    && p["type"] == kind
                    && p["text"].is_string()
            })
    })
}

fn input(item: &Value, initial: bool, model: &Model) -> bool {
    if item.get("id").is_some_and(|v| !v.is_string())
        || item.get("status").is_some_and(|v| v != "completed")
    {
        return false;
    }
    let functions = !model.settings.supported_tool_types.is_empty();
    let kind = match item.get("type") {
        Some(v) => v.as_str(),
        None => Some("message"),
    };
    match kind {
        Some("message") => {
            let kind = match item["role"].as_str() {
                Some("assistant") => "output_text",
                Some("user") => "input_text",
                Some("developer" | "system")
                    if initial || !model.compat.single_initial_system_message =>
                {
                    "input_text"
                }
                _ => return false,
            };
            only(item, &["type", "id", "role", "status", "content"])
                && (item["content"].is_string() || content(&item["content"], kind))
        }
        Some("reasoning") => {
            only(
                item,
                &[
                    "type",
                    "id",
                    "status",
                    "summary",
                    "content",
                    "encrypted_content",
                ],
            ) && item["encrypted_content"].is_null()
                && item["summary"].as_array().is_some_and(|parts| {
                    parts.is_empty() || content(&item["summary"], "summary_text")
                })
                && (item["content"].is_null() || content(&item["content"], "reasoning_text"))
        }
        Some("function_call") if functions => {
            only(
                item,
                &["type", "id", "status", "call_id", "name", "arguments"],
            ) && item["call_id"].is_string()
                && item["name"].is_string()
                && item["arguments"].is_string()
        }
        Some("function_call_output") if functions => {
            only(item, &["type", "id", "status", "call_id", "output"])
                && item["call_id"].is_string()
                && item["output"].is_string()
        }
        _ => false,
    }
}

fn function(tool: &Value) -> bool {
    only(
        tool,
        &["type", "name", "description", "parameters", "strict"],
    ) && tool["type"] == "function"
        && tool["name"].is_string()
        && tool.get("description").is_none_or(Value::is_string)
        && tool.get("parameters").is_none_or(Value::is_object)
        && tool.get("strict").is_none_or(Value::is_boolean)
}

fn option(key: &str, value: &Value, model: &Model) -> bool {
    match key {
        "model" | "input" | "stream" | "max_output_tokens" => true,
        "instructions" => value.is_string(),
        "store" => value == false,
        "tools" => {
            !model.settings.supported_tool_types.is_empty()
                && value
                    .as_array()
                    .is_some_and(|tools| tools.iter().all(function))
        }
        "parallel_tool_calls" | "tool_choice" => request::tool_option(key, value, model),
        "reasoning" => {
            only(value, &["effort", "summary"])
                && value
                    .get("effort")
                    .is_none_or(|v| request::effort(&model.compat, v))
                && value.get("summary").is_none_or(Value::is_string)
        }
        "client_metadata" => value.is_object(),
        "prompt_cache_key" => value.is_string(),
        "include" => value
            .as_array()
            .is_some_and(|a| a.iter().all(|s| s == "reasoning.encrypted_content")),
        _ => false,
    }
}

pub(super) fn validate(mut body: Value, model: &Model) -> Option<(Vec<u8>, u64)> {
    let first = body.get("instructions").is_none();
    let valid = match &body["input"] {
        Value::String(s) => !s.is_empty(),
        Value::Array(items) => {
            !items.is_empty()
                && items
                    .iter()
                    .enumerate()
                    .all(|(i, item)| input(item, first && i == 0, model))
        }
        _ => false,
    };
    if !valid
        || body["stream"] != true
        || !body.as_object()?.iter().all(|(k, v)| option(k, v, model))
    {
        return None;
    }
    // Codex supplies session identifiers and asks for encrypted reasoning even
    // on stateless endpoints. Keep those out of the upstream request.
    let fields = body.as_object_mut()?;
    for field in ["client_metadata", "prompt_cache_key", "include"] {
        fields.remove(field);
    }
    if let Some(reasoning) = fields.get_mut("reasoning") {
        reasoning.as_object_mut()?.remove("summary");
        if reasoning.get("effort").is_none() {
            fields.remove("reasoning");
        }
    }
    body["store"] = false.into();
    request::capped(body, model, "max_output_tokens")
}
