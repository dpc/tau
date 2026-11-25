//! Shared syntax for assistant message controls. Only the harness authorizes
//! and executes a control; a renderer can merely delay a plausible last line.

/// Registered control names include their exact separator.
pub const STATUS_PREFIX: &str = "tau-status: ";

/// Count the bytes of the current trailing line that could still be a control,
/// including any blank lines following it. Earlier lines remain streamable.
pub fn provisional_suffix_len(text: &str) -> usize {
    let trimmed = text.trim_end_matches([' ', '\t', '\r', '\n']);
    let start = trimmed.rfind('\n').map_or(0, |pos| pos + 1);
    let candidate = &trimmed[start..];
    if !candidate.is_empty()
        && (STATUS_PREFIX.starts_with(candidate) || candidate.starts_with(STATUS_PREFIX))
    {
        text.len() - start
    } else {
        0
    }
}
