//! Shared syntax for assistant message controls. Only the harness authorizes
//! and executes a control; a renderer can merely delay a plausible last line.

/// One transcript omission, ordered by original item, part and byte offset.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct OmittedText {
    /// Message position in the ordered terminal output.
    pub item: usize,
    /// Text part position within the message.
    pub part: usize,
    /// Byte position in the original, unabridged text part.
    pub offset: usize,
    /// Exact original UTF-8 bytes, including any removed line endings.
    pub text: String,
}

/// Check transcript references and UTF-8 boundaries without cloning any text.
pub fn valid_omissions(transcript: &[crate::ContextItem], omitted: &[OmittedText]) -> bool {
    let mut previous = None;
    for group in omitted.chunk_by(|a, b| (a.item, a.part) == (b.item, b.part)) {
        let first = &group[0];
        let key = (first.item, first.part);
        if previous.is_some_and(|last| key <= last) {
            return false;
        }
        previous = Some(key);
        let Some(crate::ContextItem::Message(message)) = transcript.get(first.item) else {
            return false;
        };
        let Some(crate::ContentPart::Text { text }) = message.content.get(first.part) else {
            return false;
        };
        let mut removed = 0usize;
        let mut cursor = 0;
        for cut in group {
            let Some(offset) = cut.offset.checked_sub(removed) else {
                return false;
            };
            if message.role != crate::ContextRole::Assistant
                || cut.text.is_empty()
                || offset < cursor
                || !text.is_char_boundary(offset)
            {
                return false;
            }
            cursor = offset;
            removed += cut.text.len();
        }
    }
    true
}

/// Materialize model-visible typed output without interpreting trailer text
/// or consulting a provider sidecar. See SPEC-provider-history-continuity.
pub fn provider_output(
    transcript: &[crate::ContextItem],
    omitted: &[OmittedText],
) -> Vec<crate::ContextItem> {
    let mut output = transcript.to_vec();
    for group in omitted.chunk_by(|a, b| (a.item, a.part) == (b.item, b.part)) {
        let first = &group[0];
        let Some(crate::ContextItem::Message(message)) = output.get_mut(first.item) else {
            unreachable!("harness trailer cut refers to a message")
        };
        let Some(crate::ContentPart::Text { text }) = message.content.get_mut(first.part) else {
            unreachable!("harness trailer cut refers to plain text")
        };
        let mut restored = String::with_capacity(
            text.len() + group.iter().map(|cut| cut.text.len()).sum::<usize>(),
        );
        let mut cursor = 0;
        for cut in group {
            let retained = cut.offset - restored.len();
            restored.push_str(&text[cursor..cursor + retained]);
            restored.push_str(&cut.text);
            cursor += retained;
        }
        restored.push_str(&text[cursor..]);
        *text = restored;
    }
    output
}

/// Registered control names include their exact separator.
pub const STATUS_PREFIX: &str = "tau-status: ";
/// Attention requests use the same assistant-message boundary as status.
pub const ATTENTION_PREFIX: &str = "tau-request-attention: ";

/// Normalize and validate a model-authored work-status title without changing
/// its source text.
///
/// # Errors
///
/// Returns an error if the normalized title is empty, longer than 160 UTF-8
/// bytes, or contains a control character or line separator.
pub fn normalize_status_title(title: &str) -> Result<&str, &'static str> {
    let title = title.trim();
    // Some provider completions pad trailers with invisible separators,
    // sometimes ending the run with SOH. Recover just that suffix; a
    // bare or interior control still fails validation.
    let without_soh = title.strip_suffix("\u{2063}\u{1}").unwrap_or(title);
    let canonical = without_soh.trim_end_matches(|c: char| {
        c == '\u{2063}' || (c.is_whitespace() && !is_forbidden_title_char(c))
    });
    if canonical.is_empty() {
        return Err("status description must not be empty");
    }
    if 160 < canonical.len() {
        return Err("status description must be at most 160 UTF-8 bytes");
    }
    if canonical.chars().any(is_forbidden_title_char) {
        return Err("status description must be one line without control characters");
    }
    Ok(canonical)
}

/// Whether a character cannot appear inside a one-line title.
fn is_forbidden_title_char(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')
}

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
