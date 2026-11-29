//! Shared syntax for assistant message controls. Only the harness authorizes
//! and executes a control; a renderer can merely delay a plausible last line.

/// Registered control names include their exact separator.
pub const STATUS_PREFIX: &str = "tau-status: ";
/// Attention requests use the same assistant-message boundary as status.
pub const ATTENTION_PREFIX: &str = "tau-request-attention: ";

const PREFIXES: [&str; 2] = [STATUS_PREFIX, ATTENTION_PREFIX];

/// Quickly exclude completed prose without registered directives.
pub fn contains_prefix(text: &str) -> bool {
    PREFIXES.iter().any(|prefix| text.contains(prefix))
}

/// Count the trailing bytes that might be a block of control lines, including
/// incomplete names and trailing whitespace. Earlier prose remains streamable.
pub fn provisional_suffix_len(text: &str) -> usize {
    let trimmed = text.trim_end_matches([' ', '\t', '\r', '\n']);
    let mut start = trimmed.rfind('\n').map_or(0, |pos| pos + 1);
    let candidate = &trimmed[start..];
    if !candidate.is_empty()
        && PREFIXES
            .iter()
            .any(|prefix| prefix.starts_with(candidate) || candidate.starts_with(prefix))
    {
        while 0 < start {
            let previous = &trimmed[..start - 1];
            let line = previous.rsplit('\n').next().unwrap_or_default();
            if !PREFIXES.iter().any(|prefix| line.starts_with(prefix)) {
                break;
            }
            start = previous.len() - line.len();
        }
        text.len() - start
    } else {
        0
    }
}
