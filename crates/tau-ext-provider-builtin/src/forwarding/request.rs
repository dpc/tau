//! Validate the supported wire subset, then serialize only the validated JSON.
use serde_json::Value;

use super::Model;
use crate::{
    ChatCompletionsCompat, ChatCompletionsReasoningEffortWire as Wire,
    ChatCompletionsReasoningReplay as Replay,
};

pub(super) fn only(value: &Value, keys: &[&str]) -> bool {
    value
        .as_object()
        .is_some_and(|obj| obj.keys().all(|k| keys.contains(&k.as_str())))
}
fn text(v: &Value) -> bool {
    v.is_string()
        || v.as_array().is_some_and(|parts| {
            !parts.is_empty()
                && parts.iter().all(|p| {
                    only(p, &["type", "text"]) && p["type"] == "text" && p["text"].is_string()
                })
        })
}
fn call(v: &Value) -> bool {
    let f = &v["function"];
    only(v, &["id", "type", "function"])
        && v["id"].is_string()
        && v["type"] == "function"
        && only(f, &["name", "arguments"])
        && f["name"].is_string()
        && f["arguments"].is_string()
}
fn assistant(m: &Value, model: &Model) -> bool {
    if !only(
        m,
        &[
            "role",
            "content",
            "tool_calls",
            "reasoning",
            "reasoning_content",
        ],
    ) {
        return false;
    }
    let replay = model.compat.reasoning_replay;
    let tools = !model.settings.supported_tool_types.is_empty();
    let valid_calls = |v: &Value| {
        tools
            && v.as_array()
                .is_some_and(|a| !a.is_empty() && a.iter().all(call))
    };
    let reasoning = |key: &str, allowed: bool| m.get(key).is_none_or(|v| allowed && v.is_string());
    reasoning("reasoning", replay != Replay::ReasoningContent)
        && reasoning("reasoning_content", replay != Replay::Reasoning)
        && m.get("tool_calls").is_none_or(valid_calls)
        && (text(&m["content"])
            || (m["content"].is_null()
                && (m.get("tool_calls").is_some()
                    || m.get("reasoning").is_some()
                    || m.get("reasoning_content").is_some())))
}
fn message(m: &Value, index: usize, model: &Model) -> bool {
    match m["role"].as_str() {
        Some("assistant") => assistant(m, model),
        Some("tool") => {
            !model.settings.supported_tool_types.is_empty()
                && only(m, &["role", "tool_call_id", "content"])
                && m["tool_call_id"].is_string()
                && text(&m["content"])
        }
        Some("system" | "developer") if 0 < index && model.compat.single_initial_system_message => {
            false
        }
        Some("user" | "developer" | "system") => {
            only(m, &["role", "content"]) && text(&m["content"])
        }
        _ => false,
    }
}
fn tool(v: &Value) -> bool {
    let f = &v["function"];
    only(v, &["type", "function"])
        && v["type"] == "function"
        && only(f, &["name", "parameters", "description", "strict"])
        && f["name"].is_string()
        && f.get("parameters").is_none_or(Value::is_object)
        && f.get("description").is_none_or(Value::is_string)
        && f.get("strict").is_none_or(Value::is_boolean)
}
pub(super) fn effort(c: &ChatCompletionsCompat, v: &Value) -> bool {
    let Some(e) = &c.reasoning_effort else {
        return false;
    };
    use tau_proto::NativeReasoningEffort::{Max, XHigh};
    e.mapping.iter().any(|band| {
        let label = match (e.wire, band.level) {
            (Wire::Omit, _) => return false,
            (Wire::OpenAi, XHigh | Max) => "high",
            (_, level) => level.as_str(),
        };
        v == label
    })
}
pub(super) fn tool_option(key: &str, v: &Value, m: &Model) -> bool {
    match key {
        "tool_choice" => {
            m.compat.tool_choice && matches!(v.as_str(), Some("auto" | "none" | "required"))
        }
        "parallel_tool_calls" => m.compat.parallel_tool_calls && v.is_boolean(),
        _ => false,
    }
}
fn option(key: &str, v: &Value, m: &Model, cap: &str) -> bool {
    let c = &m.compat;
    match key {
        "model" | "stream" | "messages" => true,
        "n" => v == 1,
        "temperature" | "top_p" | "frequency_penalty" | "presence_penalty" => v.is_number(),
        "seed" => v.is_i64(),
        "stop" => v.is_string() || v.as_array().is_some_and(|a| a.iter().all(Value::is_string)),
        "stream_options" => {
            c.stream_options && only(v, &["include_usage"]) && v["include_usage"].is_boolean()
        }
        "tools" => {
            !m.settings.supported_tool_types.is_empty()
                && v.as_array().is_some_and(|a| a.iter().all(tool))
        }
        "tool_choice" | "parallel_tool_calls" => tool_option(key, v, m),
        "reasoning_effort" => effort(c, v),
        _ => key == cap,
    }
}
pub(super) fn validate(body: Value, model: &Model) -> Option<(Vec<u8>, u64)> {
    let cap = if model.compat.max_completion_tokens {
        "max_completion_tokens"
    } else {
        "max_tokens"
    };
    let messages = body["messages"].as_array()?;
    if body["stream"] != true
        || messages.is_empty()
        || !messages
            .iter()
            .enumerate()
            .all(|(i, v)| message(v, i, model))
        || !body
            .as_object()?
            .iter()
            .all(|(k, v)| option(k, v, model, cap))
    {
        return None;
    }
    capped(body, model, cap)
}
pub(super) fn capped(mut body: Value, model: &Model, cap: &str) -> Option<(Vec<u8>, u64)> {
    let max = body
        .as_object_mut()?
        .entry(cap)
        .or_insert(model.max.into())
        .as_u64()?;
    (0 < max && max <= model.max.into()).then_some((serde_json::to_vec(&body).ok()?, max))
}
