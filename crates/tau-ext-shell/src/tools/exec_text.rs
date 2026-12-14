//! Budget the string selected by code mode, including any recovery notice.

use tau_proto::{MAX_EXEC_CAPTURE_BYTES, ToolOutput};

use crate::shell_output_spool::{MAX_SAVED_OUTPUT_BYTES, append_prefix_metadata};

/// Append to a bounded rendering without filling a UTF-8 gap with later text.
pub(super) fn append(prefix: &mut String, total: &mut usize, text: &str) {
    if prefix.len() == *total {
        let end = text.floor_char_boundary(MAX_SAVED_OUTPUT_BYTES - prefix.len());
        prefix.push_str(&text[..end]);
    }
    *total = total.saturating_add(text.len());
}

/// `prefix` covers at least the saved-output budget or the entire selection.
/// Save only selected records, never notices or unrequested results.
pub(super) fn render(prefix: String, total: usize, notice: String, reserved: usize) -> ToolOutput {
    render_selection(prefix, total, notice, None, reserved)
}

fn render_selection(
    mut prefix: String,
    total: usize,
    mut notice: String,
    paths: Option<&[&str]>,
    reserved: usize,
) -> ToolOutput {
    let budget = MAX_EXEC_CAPTURE_BYTES - reserved;
    if total.saturating_add(notice.len()) <= budget {
        prefix.push_str(&notice);
        return ToolOutput::new().body(prefix);
    }

    prefix.truncate(prefix.floor_char_boundary(MAX_SAVED_OUTPUT_BYTES));
    let output = append_prefix_metadata(ToolOutput::new(), &prefix, prefix.len() < total);
    // Ordinary code-mode results select only the body. Render just the
    // recovery block with shared escaping so the path survives selection.
    let recovery = output
        .clone()
        .into_response()
        .expect("valid retention")
        .render();
    notice.push_str("\n\n[1 MiB output limit reached.]\n");
    notice.push_str(&recovery);
    let remaining = budget
        .checked_sub(notice.len())
        .expect("bounded recovery notice");
    let end = match paths {
        None => prefix.floor_char_boundary(remaining),
        Some(records) => {
            let mut end = 0;
            for (i, record) in records.iter().enumerate() {
                let next = end + usize::from(i != 0) + record.len();
                if next > remaining {
                    break;
                }
                end = next;
            }
            end
        }
    };
    prefix.truncate(end);
    prefix.push_str(&notice);
    output.body(prefix)
}

/// Select the count header and the corresponding UI statistic.
pub(super) enum Listing {
    Entries,
    Matches,
}

/// Render complete pathname records, reserving any request-limit notice.
pub(super) fn listing(
    records: &[&str],
    notice: Option<String>,
    display_args: String,
    kind: Listing,
) -> crate::display::ToolOutput {
    let count_key = match kind {
        Listing::Entries => "entries",
        Listing::Matches => "matches",
    };
    let full = records.join("\n");
    let total = full.len();
    let suffix = notice
        .as_ref()
        .map(|n| format!("\n\n[{n}]"))
        .unwrap_or_default();
    let mut output = render_selection(full, total, suffix, Some(records), 0)
        .custom_header(count_key, records.len().to_string());
    if notice.is_some() {
        output = output.custom_header("limit_reached", "true");
    }
    if output.retention().is_some() {
        output = output
            .custom_header("total_lines", records.len().to_string())
            .custom_header("total_bytes", total.to_string());
    }
    let mut display = crate::display::ok_display(display_args);
    display.stats = crate::display::text_stats(output.body_text());
    if matches!(kind, Listing::Matches) {
        display.stats.matches = Some(records.len() as u64);
    }
    let result = output.into_cbor().expect("valid listing");
    crate::display::describe_output_limits(&mut display, &result);
    crate::display::ToolOutput {
        result,
        display,
        provider_content: Vec::new(),
    }
}
