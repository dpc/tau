//! Inline emoji shortcode completion for later prompt lines.

use tau_cli_term_raw::Candidate;

use super::replace_candidate;

/// Cap candidates before constructing their full-draft replacements.
const MAX_CANDIDATES: usize = 32;

/// Common spellings that GitHub's shortcode list doesn't provide.
const ALIASES: &[(&str, &str)] = &[("check", "✅")];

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
    if !is_shortcode(partial)
        || !is_shortcode(suffix.strip_suffix(':').unwrap_or(suffix))
        || (closed && !suffix.is_empty())
    {
        return Vec::new();
    }

    matching_emoji(partial, closed)
        .take(MAX_CANDIDATES)
        .map(|(name, emoji)| {
            replace_candidate(
                Candidate {
                    label: match name {
                        Some(name) => format!("{} :{name}:", emoji.as_str()),
                        None => emoji.as_str().to_owned(),
                    },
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

/// Validate a shortcode body without its surrounding colons.
fn is_shortcode(text: &str) -> bool {
    text.bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'+' | b'-'))
}

/// Keep exact shortcodes first, then shortcode prefixes, then Unicode name
/// matches.
fn matching_emoji(
    partial: &str,
    closed: bool,
) -> impl Iterator<Item = (Option<&str>, &'static emojis::Emoji)> {
    let aliases = ALIASES
        .iter()
        .filter(move |(name, _)| {
            *name == partial || (!closed && !partial.is_empty() && name.starts_with(partial))
        })
        .filter_map(|(name, glyph)| Some((*name, emojis::get(glyph)?)));
    let exact = aliases
        .clone()
        .find(|(name, _)| *name == partial)
        .map(|(_, emoji)| emoji)
        .or_else(|| emojis::get_by_shortcode(partial));
    let alias_prefixes = aliases
        .clone()
        .filter(move |(name, _)| *name != partial)
        .map(|(name, emoji)| (Some(name), emoji));
    let shortcode_prefixes = emojis::iter()
        .take_while(move |_| !closed)
        .flat_map(move |emoji| {
            emoji.shortcodes().filter_map(move |name| {
                (name != partial && name.starts_with(partial)).then_some((Some(name), emoji))
            })
        });
    let query = partial.replace(['_', '-'], " ");
    let names = emojis::iter()
        .take_while(move |_| !closed && !partial.is_empty())
        .filter(move |emoji| {
            matches_name(emoji.name(), &query)
                && !emoji.shortcodes().any(|name| name.starts_with(partial))
                && !aliases.clone().any(|(_, alias)| alias == *emoji)
        })
        .map(|emoji| (emoji.shortcode(), emoji));

    exact
        .map(|emoji| (Some(partial), emoji))
        .into_iter()
        .chain(shortcode_prefixes)
        .chain(alias_prefixes)
        .chain(names)
}

/// Match the start of any word, allowing a query to span several words.
fn matches_name(name: &str, query: &str) -> bool {
    std::iter::once(name)
        .chain(name.match_indices(' ').map(|(i, _)| &name[i + 1..]))
        .any(|tail| {
            tail.as_bytes()
                .get(..query.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(query.as_bytes()))
        })
}
