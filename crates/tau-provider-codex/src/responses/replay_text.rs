//! Project intentional semantic text edits without rebuilding provider content.

use std::ops::Range;

use serde_json::{Map, Value};

use super::{is_responses_text_part, rebuilt_message_content, rebuilt_output_text_part};

/// Keep every provider part at its original position. Project line removals
/// onto the source byte ranges so retained text keeps its IDs and annotations.
pub(super) fn project(object: &mut Map<String, Value>, text_parts: &[&str]) {
    let Some(content) = object.get_mut("content").and_then(Value::as_array_mut) else {
        object.insert("content".to_owned(), rebuilt_message_content(text_parts));
        return;
    };
    let mut slots: Vec<_> = content
        .iter_mut()
        .filter(|part| is_responses_text_part(part))
        .collect();
    if slots.is_empty() {
        content.extend(text_parts.iter().map(|text| rebuilt_output_text_part(text)));
        return;
    }
    if slots.len() == text_parts.len() {
        for (part, &text) in slots.into_iter().zip(text_parts) {
            part["text"] = text.into();
        }
        return;
    }
    let text = text_parts.join("\n");
    let original: String = slots
        .iter()
        .map(|part| part["text"].as_str().expect("text slot"))
        .collect();
    if let Some(ranges) = retained_lines(&original, &text) {
        project_ranges(slots, &original, &ranges);
    } else {
        // For arbitrary replacement text there is no reliable mapping to old
        // slots. Preserve matching whole slots at both ends of the edit.
        let mut rest = text.as_str();
        let mut slots = slots.as_mut_slice();
        while slots.len() > 1
            && let Some(after) = rest.strip_prefix(slots[0]["text"].as_str().expect("text slot"))
        {
            rest = after;
            slots = &mut slots[1..];
        }
        while slots.len() > 1
            && let Some(before) =
                rest.strip_suffix(slots[slots.len() - 1]["text"].as_str().expect("text slot"))
        {
            rest = before;
            slots = slots.split_last_mut().expect("nonempty slots").1;
        }
        slots[0]["text"] = rest.into();
        for slot in &mut slots[1..] {
            slot["text"] = "".into();
        }
    }
}

/// Align retained lines, including the final line whose terminator the harness
/// can remove with the trailer. Coalesce adjacent spans before walking slots.
fn retained_lines(original: &str, mut target: &str) -> Option<Vec<Range<usize>>> {
    let mut ranges: Vec<Range<usize>> = Vec::new();
    let mut start = 0;
    for line in original.split_inclusive('\n') {
        if target.is_empty() {
            break;
        }
        let retained = if let Some(rest) = target.strip_prefix(line) {
            target = rest;
            line.len()
        } else if line
            .strip_suffix('\n')
            .map(|s| s.strip_suffix('\r').unwrap_or(s))
            == Some(target)
        {
            let len = target.len();
            target = "";
            len
        } else {
            0
        };
        if retained != 0 {
            if let Some(previous) = ranges.last_mut()
                && previous.end == start
            {
                previous.end += retained;
            } else {
                ranges.push(start..start + retained);
            }
        }
        start += line.len();
    }
    target.is_empty().then_some(ranges)
}

/// Intersect ordered, non-overlapping retained ranges with ordered text slots.
fn project_ranges(slots: Vec<&mut Value>, original: &str, mut ranges: &[Range<usize>]) {
    let mut start = 0;
    for slot in slots {
        let end = start + slot["text"].as_str().expect("text slot").len();
        let mut text = String::new();
        while let Some(range) = ranges.first()
            && range.start < end
        {
            text.push_str(&original[range.start.max(start)..range.end.min(end)]);
            if range.end > end {
                break;
            }
            ranges = &ranges[1..];
        }
        slot["text"] = text.into();
        start = end;
    }
}
