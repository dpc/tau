//! Render Python shell results with the same process headers, escaping and
//! blank-line framing as native tool results. Display text is not a codec.

use std::hash::{DefaultHasher, Hash, Hasher};

use monty_types::DisplayDict;
use serde_json::Value;
use tau_proto::{ShellProcessFacts, ToolOutput, ToolResponseHeader};

/// Detect Python edits without retaining another copy of the captured streams.
/// This is only a display hint, never a source of process or routing facts.
fn fingerprint(out: &str, err: &str, body: &str) -> u64 {
    let mut hash = DefaultHasher::new();
    (out, err, body).hash(&mut hash);
    hash.finish()
}

/// Compact, private display metadata carried in Monty's opaque heading slot.
#[derive(serde::Serialize, serde::Deserialize)]
struct ShellHeading {
    /// Original VM handle used for recall and trace entries.
    id: u64,
    /// Bounded command supplied by the harness.
    command: String,
    /// Display-only change detector for the original capture.
    original: u64,
}

/// Validate the origin sent by the harness before attaching it to the dict.
pub(super) fn heading(origin: Value, result: &Value) -> Option<String> {
    let (id, command) = serde_json::from_value(origin).ok()?;
    let field = |key: &str| result[key].as_str().unwrap_or_default();
    let original = fingerprint(field("stdout"), field("stderr"), field("body"));
    serde_json::to_string(&ShellHeading {
        id,
        command,
        original,
    })
    .ok()
}

/// Missing required fields fall back to ordinary dictionary formatting.
pub(super) fn format(name: &str, heading: &str, value: &dyn DisplayDict) -> Option<String> {
    let ShellHeading {
        id,
        command,
        original,
    } = serde_json::from_str(heading).ok()?;
    let body = value.get_str(&["body"])?;
    let stdout = value.get_str(&["stdout"])?;
    let stderr = value.get_str(&["stderr"])?;
    let reason = value.get_str(&["shell_process_facts", "reason"])?;
    let reason = serde_json::from_value(Value::String(reason.into())).ok()?;
    let number = |key| {
        value
            .get_int(&["shell_process_facts", key])
            .map(i32::try_from)
            .transpose()
            .ok()
    };
    let facts = ShellProcessFacts::new(reason, number("exit_code")?, number("signal")?).ok()?;
    let mut response = ToolOutput::new()
        .custom_header(format!("{id} {name}"), command)
        .shell_process_facts(facts)
        .into_response()
        .ok()?;
    let mut note = |key: &str, value: &str| {
        response.headers.push(ToolResponseHeader {
            key: key.into(),
            value: value.into(),
        });
    };
    if value.get_bool(&["truncated"])? {
        note(
            "streams_truncated",
            "true (check body for additional lines)",
        );
    }
    if !value.get_bool(&["valid_utf8"])? {
        note("valid_utf8", "false");
    }
    let omitted = value.is_dict(&["output_retention", "omission"]);
    if omitted {
        note("ordered_body_incomplete", "true");
    }
    if value.is_dict(&["output_retention", "saved", "available"]) {
        let path = value.get_str(&["output_retention", "saved", "available", "path"])?;
        if value.get_bool(&[
            "output_retention",
            "saved",
            "available",
            "complete_rendering",
        ])? {
            note("full_output_path", path);
        } else {
            note("saved_output_path", path);
            note("saved_output_truncated", "true");
        }
    } else if value.get_str(&["output_retention", "saved"]) == Some("unavailable") {
        note("saved_output_unavailable", "true");
    }

    // Suffixes can also occur in literal command output. Do not attempt to
    // decode interleaving from them after an omission or a Python edit.
    if omitted || original != fingerprint(stdout, stderr, body) || body.is_empty() {
        // Lead with diagnostics so a large stdout cannot push them past
        // the display budget. Count payload lines, including blank records.
        if !stdout.is_empty() && !stderr.is_empty() {
            let start = stderr.lines().count() + 1;
            note(
                "output",
                &format!("grouped stderr then stdout; stdout starts at payload line {start}"),
            );
        }
        let mut streams = [stderr, stdout].into_iter().filter(|s| !s.is_empty());
        if let Some(first) = streams.next() {
            response
                .body
                .push_str(first.strip_suffix('\n').unwrap_or(first));
            if let Some(second) = streams.next() {
                response.body.push('\n');
                response
                    .body
                    .push_str(second.strip_suffix('\n').unwrap_or(second));
            } else if response.body.is_empty() {
                response.body.push('\n');
            }
        }
    } else {
        response.body = body.into();
    }
    Some(response.render())
}
