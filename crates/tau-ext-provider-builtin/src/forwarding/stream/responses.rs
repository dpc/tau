//! Relay only named, typed Responses events. In particular, never copy the
//! upstream's echoed instructions, metadata, tools, or error details.
use std::time::Instant;

use serde_json::{Value, json};

use super::{Frame, Model, Ticket, Usage, chunk, project};

fn part(value: &mut Value, kind: &str) -> Option<()> {
    project(value, &["type", "text"], &[], &[])?;
    value["text"].as_str()?;
    (value["type"] == kind).then_some(())
}

fn assistant_part(value: &mut Value) -> Option<()> {
    match value["type"].as_str()? {
        "output_text" => {
            part(value, "output_text")?;
            // Clients require the array, but never relay upstream annotations.
            value["annotations"] = json!([]);
        }
        "refusal" => {
            project(value, &["type", "refusal"], &[], &[])?;
            value["refusal"].as_str()?;
        }
        _ => return None,
    }
    Some(())
}

fn item(value: &mut Value, model: &Model) -> Option<()> {
    value["id"].as_str()?;
    match value["type"].as_str()? {
        "message" if value["role"] == "assistant" => {
            project(value, &["type", "id", "role", "status"], &[], &["content"])?;
            for p in value["content"].as_array_mut()? {
                assistant_part(p)?;
            }
        }
        "reasoning" => {
            project(
                value,
                &["type", "id", "status"],
                &[],
                &["summary", "content"],
            )?;
            for (key, kind) in [("summary", "summary_text"), ("content", "reasoning_text")] {
                if let Some(parts) = value.get_mut(key) {
                    for p in parts.as_array_mut()? {
                        part(p, kind)?;
                    }
                }
            }
        }
        "function_call" if !model.settings.supported_tool_types.is_empty() => {
            project(
                value,
                &["type", "id", "status", "name", "arguments", "call_id"],
                &[],
                &[],
            )?;
            for field in ["name", "arguments", "call_id"] {
                value[field].as_str()?;
            }
        }
        _ => return None,
    }
    Some(())
}

fn response(value: &mut Value, model: &Model, terminal: bool, ticket: &mut Ticket) -> Option<()> {
    let expected = if terminal { "completed" } else { "in_progress" };
    if value["status"] != expected
        || !value["error"].is_null()
        || !value["incomplete_details"].is_null()
    {
        return None;
    }
    project(
        value,
        &["id", "object", "model", "status", "output_text"],
        &["created_at"],
        &["output", "usage"],
    )?;
    value["id"].as_str()?;
    for output in value["output"].as_array_mut()? {
        item(output, model)?;
    }
    if !value["usage"].is_null() {
        let usage = &mut value["usage"];
        project(
            usage,
            &[],
            &["input_tokens", "output_tokens", "total_tokens"],
            &["input_tokens_details", "output_tokens_details"],
        )?;
        for (details, field) in [
            ("input_tokens_details", "cached_tokens"),
            ("output_tokens_details", "reasoning_tokens"),
        ] {
            if !usage[details].is_null() {
                project(&mut usage[details], &[], &[field], &[])?;
            }
        }
        if terminal {
            ticket.usage = Usage::parse(
                &json!({
                    "prompt_tokens":usage["input_tokens"], "completion_tokens":usage["output_tokens"],
                    "prompt_tokens_details":usage["input_tokens_details"], "completion_tokens_details":usage["output_tokens_details"]
                }),
                &model.settings,
            );
        }
    }
    Some(())
}

pub(super) fn event(frame: Frame, ticket: &mut Ticket, model: &Model) -> Option<(Vec<u8>, bool)> {
    let mut event: Value = serde_json::from_slice(&frame.data).ok()?;
    let name = event["type"].as_str()?.to_owned();
    if frame.name.as_deref().is_some_and(|n| n != name.as_bytes()) || !event["error"].is_null() {
        return None;
    }
    let terminal = name == "response.completed";
    let indexes = &["sequence_number", "output_index", "content_index"];
    match name.as_str() {
        "response.created" | "response.in_progress" | "response.completed" => {
            project(&mut event, &["type"], &["sequence_number"], &["response"])?;
            response(&mut event["response"], model, terminal, ticket)?;
        }
        "response.output_item.added" | "response.output_item.done" => {
            project(&mut event, &["type"], indexes, &["item"])?;
            item(&mut event["item"], model)?;
        }
        "response.content_part.added" | "response.content_part.done" => {
            project(&mut event, &["type", "item_id"], indexes, &["part"])?;
            let part_value = &mut event["part"];
            if part_value["type"] == "reasoning_text" {
                part(part_value, "reasoning_text")?;
            } else {
                assistant_part(part_value)?;
            }
        }
        "response.refusal.done" => {
            project(&mut event, &["type", "item_id", "refusal"], indexes, &[])?;
            event["refusal"].as_str()?;
        }
        "response.refusal.delta"
        | "response.output_text.delta"
        | "response.reasoning_text.delta"
        | "response.function_call_arguments.delta" => {
            project(&mut event, &["type", "item_id", "delta"], indexes, &[])?;
            if !event["delta"].as_str()?.is_empty() {
                ticket.first.get_or_insert_with(Instant::now);
            }
        }
        "response.output_text.done" | "response.reasoning_text.done" => {
            project(&mut event, &["type", "item_id", "text"], indexes, &[])?;
            event["text"].as_str()?;
        }
        "response.function_call_arguments.done" => {
            project(
                &mut event,
                &["type", "item_id", "arguments", "name"],
                indexes,
                &[],
            )?;
            event["arguments"].as_str()?;
        }
        _ => return None,
    }
    Some((
        chunk(Some(&name), &serde_json::to_vec(&event).ok()?),
        terminal,
    ))
}
