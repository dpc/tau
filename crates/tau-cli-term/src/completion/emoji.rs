//! Inline emoji shortcode completion for later prompt lines.

use tau_cli_term_raw::Candidate;

use super::replace_candidate;

/// Cap candidates before constructing their full-draft replacements.
const MAX_CANDIDATES: usize = 32;

/// Completes a standalone `:` or `:shortcode` token after a draft newline.
pub(super) fn candidates(buffer: &str, cursor: usize) -> Vec<Candidate> {
    // Emoji tokens are prose, so a quote on a previous line cannot hide one.
    let prefix = buffer[..cursor]
        .rsplit(char::is_whitespace)
        .next()
        .unwrap_or_default();
    let Some(partial) = prefix.strip_prefix(':') else {
        return Vec::new();
    };
    let before = &buffer[..cursor - prefix.len()];
    if !before.contains('\n') {
        return Vec::new();
    }

    let after_cursor = &buffer[cursor..];
    let suffix_end = after_cursor
        .find(char::is_whitespace)
        .unwrap_or(after_cursor.len());
    let (suffix, after) = after_cursor.split_at(suffix_end);
    let (partial, closed) = partial
        .strip_suffix(':')
        .map_or((partial, false), |name| (name, true));
    if !suffix
        .strip_suffix(':')
        .unwrap_or(suffix)
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'+' | b'-'))
        || (closed && !suffix.is_empty())
    {
        return Vec::new();
    }

    let exact = emojis::get_by_shortcode(partial).map(|emoji| (partial, emoji));
    let longer = emojis::iter().flat_map(|emoji| {
        emoji.shortcodes().filter_map(move |name| {
            (!closed && name != partial && name.starts_with(partial)).then_some((name, emoji))
        })
    });
    exact
        .into_iter()
        .chain(longer)
        .take(MAX_CANDIDATES)
        .map(|(name, emoji)| {
            replace_candidate(
                Candidate {
                    label: format!("{} :{name}:", emoji.as_str()),
                    description: emoji.name().to_owned(),
                    replacement: String::new(),
                    cursor: 0,
                    acceptance: None,
                },
                before,
                emoji.as_str(),
                after,
            )
        })
        .collect()
}
