//! Deterministic, bounded contextual line diffs for external edit observations.

use similar::{ChangeTag, DiffOp, TextDiff};

use super::{
    MESSAGE_PAYLOAD_ENVELOPE, MESSAGE_TEXT_MAX_BYTES, MessageEdited, edit_excerpt,
    visible_escape_message_body,
};

/// Leaves room for trust attributes and close framing in the 2-KiB body
/// reserve.
const BODY_BYTES: usize = 1_900;
/// Admission bounds Myers work and token/operation storage, not elapsed time.
const MAX_LINES: usize = 2_048;
/// Conservative deterministic worst-case token comparison budget.
const MAX_LINE_PRODUCT: usize = 262_144;
/// Spend the output on several distinct locations rather than one giant hunk.
const MAX_HUNKS: usize = 3;

/// A borrowed source row; no full source line is copied into diff scratch.
struct Row<'a> {
    /// Whether this row was removed, inserted or retained as context.
    tag: ChangeTag,
    /// Exact source line, including its original newline when present.
    text: &'a str,
    /// Opposite source line in the same replacement, or empty if unpaired.
    counterpart: &'a str,
}

/// Render real grouped line hunks within the existing escaped body reservation.
pub(super) fn render(fact: &MessageEdited) -> String {
    let Some(before) = fact
        .previous_text
        .as_deref()
        .filter(|text| text.len() <= MESSAGE_TEXT_MAX_BYTES)
    else {
        return format!(
            "Previous text unavailable.\nNew text: {}",
            edit_excerpt(&fact.text)
        );
    };
    let old_lines = before.split_inclusive('\n').count();
    let new_lines = fact.text.split_inclusive('\n').count();
    if old_lines + new_lines > MAX_LINES || old_lines * new_lines > MAX_LINE_PRODUCT {
        return abbreviated(before, &fact.text, old_lines, new_lines);
    }
    // Never use similar's wall-clock deadline: live and cold projection must
    // make exactly the same admission and presentation decisions.
    let old = before.split_inclusive('\n').collect::<Vec<_>>();
    let new = fact.text.split_inclusive('\n').collect::<Vec<_>>();
    // Use the exact admitted LF tokens. Similar's convenience tokenizer also
    // splits bare CR, which would otherwise bypass the counted token bound.
    let diff = TextDiff::configure().diff_slices(&old, &new);
    let groups = diff.grouped_ops(1);
    let shown = groups.len().min(MAX_HUNKS);
    let mut output = String::new();
    for group in groups.iter().take(shown) {
        output.push_str(&render_group(&diff, group, (BODY_BYTES - 64) / shown));
    }
    if shown < groups.len() {
        output.push_str("[... additional hunks omitted]\n");
    }
    if output.ends_with('\n') {
        output.pop();
    }
    output
}

/// Prioritize changed rows before fitting optional context in source order.
fn render_group(diff: &TextDiff<'_, '_, '_, str>, group: &[DiffOp], budget: usize) -> String {
    let first = &group[0];
    let last = &group[group.len() - 1];
    let old_count = last.old_range().end - first.old_range().start;
    let new_count = last.new_range().end - first.new_range().start;
    let mut output = header(
        first.old_range().start,
        old_count,
        first.new_range().start,
        new_count,
    );
    let old = diff.old_slices();
    let new = diff.new_slices();
    let rows = group
        .iter()
        .flat_map(|op| {
            // The group shares one display budget; only each replacement
            // shares line ordinals. Pure inserts/deletes have an empty
            // opposite range.
            let old_rows = &old[op.old_range()];
            let new_rows = &new[op.new_range()];
            op.iter_slices(old, new).flat_map(move |(tag, lines)| {
                lines.iter().enumerate().map(move |(index, &text)| Row {
                    tag,
                    text,
                    counterpart: match tag {
                        ChangeTag::Delete => new_rows.get(index).copied().unwrap_or(""),
                        ChangeTag::Insert => old_rows.get(index).copied().unwrap_or(""),
                        ChangeTag::Equal => text,
                    },
                })
            })
        })
        .collect::<Vec<_>>();
    let removed = rows
        .iter()
        .filter(|row| row.tag == ChangeTag::Delete)
        .count();
    let inserted = rows
        .iter()
        .filter(|row| row.tag == ChangeTag::Insert)
        .count();
    let mut old_remaining = removed.min(if inserted == 0 { 4 } else { 2 });
    let mut new_remaining = inserted.min(if removed == 0 { 4 } else { 2 });
    let selected = old_remaining + new_remaining;
    // One gap marker per displayed row plus a final gap, including context.
    let mut available = budget.saturating_sub(output.len() + 192);
    let row_budget = available / selected.max(1);
    let mut rendered = vec![None; rows.len()];
    for (index, row) in rows.iter().enumerate() {
        let remaining = match row.tag {
            ChangeTag::Delete => &mut old_remaining,
            ChangeTag::Insert => &mut new_remaining,
            ChangeTag::Equal => continue,
        };
        if *remaining == 0 {
            continue;
        }
        *remaining -= 1;
        let text = render_row(row, row_budget);
        available = available.saturating_sub(text.len());
        rendered[index] = Some(text);
    }
    let mut context = 0;
    for (index, row) in rows.iter().enumerate() {
        if row.tag == ChangeTag::Equal && 96 <= available && context < 2 {
            let text = render_row(row, available.min(160));
            available -= text.len();
            rendered[index] = Some(text);
            context += 1;
        }
    }
    let mut omitted = false;
    for text in rendered {
        if let Some(text) = text {
            if omitted {
                output.push_str("[... lines omitted]\n");
                omitted = false;
            }
            output.push_str(&text);
        } else {
            omitted = true;
        }
    }
    if omitted {
        output.push_str("[... lines omitted]\n");
    }
    output
}

/// Format unified-diff coordinates, including the empty-side convention.
fn header(old: usize, old_count: usize, new: usize, new_count: usize) -> String {
    format!(
        "@@ -{},{} +{},{} @@\n",
        old + usize::from(old_count != 0),
        old_count,
        new + usize::from(new_count != 0),
        new_count
    )
}

/// Keep line endings observable and clip long lines around the first change.
fn render_row(row: &Row<'_>, budget: usize) -> String {
    let sign = match row.tag {
        ChangeTag::Delete => '-',
        ChangeTag::Insert => '+',
        ChangeTag::Equal => ' ',
    };
    let source = row.text.strip_suffix('\n').unwrap_or(row.text);
    // Ordinary post bodies often both lack a final LF. Mark the absence only
    // when it distinguishes this row from its paired version.
    let newline = if !row.text.ends_with('\n') && row.counterpart.ends_with('\n') {
        " [no final newline]"
    } else {
        ""
    };
    let limit = budget.saturating_sub(3 + newline.len());
    let plain = escaped_prefix(source, 0, limit);
    let text = if plain.1 == source.len() && plain.0.len() <= limit {
        plain.0
    } else {
        let shared = source
            .chars()
            .zip(row.counterpart.chars())
            .take_while(|(a, b)| a == b)
            .map(|(ch, _)| ch.len_utf8())
            .sum::<usize>();
        // Even worst-case visible escaping of this leading context cannot use
        // the whole row budget before reaching the changed character.
        let mut start = shared.saturating_sub((limit / 32).min(24));
        while !source.is_char_boundary(start) {
            start -= 1;
        }
        let label = format!("[... byte {start}] ");
        let tail = " [... text omitted]";
        let (mut text, end) = escaped_prefix(
            source,
            start,
            limit.saturating_sub(label.len() + tail.len()),
        );
        if end < source.len() {
            text.push_str(tail);
        }
        format!("{label}{text}")
    };
    format!("{sign} {text}{newline}\n")
}

/// Escape bounded source bytes, then retain a UTF-8-safe final escaped prefix.
fn escaped_prefix(source: &str, start: usize, budget: usize) -> (String, usize) {
    let mut end = source.len().min(start.saturating_add(budget));
    while !source.is_char_boundary(end) {
        end -= 1;
    }
    let visible = visible_escape_message_body(&source[start..end]);
    let mut text = MESSAGE_PAYLOAD_ENVELOPE.escape_body(&visible).into_owned();
    if text.len() > budget {
        let mut keep = budget;
        while !text.is_char_boundary(keep) {
            keep -= 1;
        }
        text.truncate(keep);
        // The original source does not fit even if this was its final raw
        // slice.
        end = start;
    }
    (text, end)
}

/// Above the work bound, scan line boundaries and explicitly abbreviate the
/// replacement range rather than running an unbounded line diff.
fn abbreviated(old: &str, new: &str, old_lines: usize, new_lines: usize) -> String {
    let prefix = old
        .split_inclusive('\n')
        .zip(new.split_inclusive('\n'))
        .take_while(|(a, b)| a == b)
        .count();
    let suffix = old
        .split_inclusive('\n')
        .rev()
        .zip(new.split_inclusive('\n').rev())
        .take(old_lines.min(new_lines) - prefix)
        .take_while(|(a, b)| a == b)
        .count();
    let removed = old_lines - prefix - suffix;
    let added = new_lines - prefix - suffix;
    let mut output =
        String::from("Abbreviated line-range replacement; interior changes omitted.\n");
    output.push_str(&header(prefix, removed, prefix, added));
    let first_old = old
        .split_inclusive('\n')
        .nth(prefix)
        .filter(|_| removed != 0)
        .unwrap_or("");
    let first_new = new
        .split_inclusive('\n')
        .nth(prefix)
        .filter(|_| added != 0)
        .unwrap_or("");
    if removed != 0 {
        output.push_str(&render_row(
            &Row {
                tag: ChangeTag::Delete,
                text: first_old,
                counterpart: first_new,
            },
            360,
        ));
    }
    if added != 0 {
        output.push_str(&render_row(
            &Row {
                tag: ChangeTag::Insert,
                text: first_new,
                counterpart: first_old,
            },
            360,
        ));
    }
    if 1 < removed || 1 < added {
        output.push_str("[... interior lines omitted; final boundary below]\n");
        output.push_str(&header(
            old_lines - suffix - usize::from(removed != 0),
            usize::from(removed != 0),
            new_lines - suffix - usize::from(added != 0),
            usize::from(added != 0),
        ));
        let last_old = old
            .split_inclusive('\n')
            .nth(old_lines.saturating_sub(suffix + 1))
            .unwrap_or("");
        let last_new = new
            .split_inclusive('\n')
            .nth(new_lines.saturating_sub(suffix + 1))
            .unwrap_or("");
        if removed != 0 {
            output.push_str(&render_row(
                &Row {
                    tag: ChangeTag::Delete,
                    text: last_old,
                    counterpart: last_new,
                },
                360,
            ));
        }
        if added != 0 {
            output.push_str(&render_row(
                &Row {
                    tag: ChangeTag::Insert,
                    text: last_new,
                    counterpart: last_old,
                },
                360,
            ));
        }
    }
    if output.ends_with('\n') {
        output.pop();
    }
    output
}
