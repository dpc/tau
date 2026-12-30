//! Shared token boundaries for completion rule selection and path replacement.

/// One cursor token, retaining raw ranges and a decoded path prefix.
pub struct CompletionToken<'a> {
    /// Raw token bytes up to the cursor.
    pub prefix: &'a str,
    /// Raw token bytes after the cursor.
    pub suffix: &'a str,
    /// Draft text before the complete token.
    pub before: &'a str,
    /// Draft text after the complete token.
    pub after: &'a str,
    /// Token prefix with shell-like quotes and escapes removed.
    pub decoded: String,
}

/// Find the cursor token without evaluating shell expansion or substitutions.
///
/// In ordinary prompts, an apostrophe after an alphanumeric character does
/// not open a quote, and one between alphanumeric characters does not close
/// it. Explicit bang commands retain shell quoting, including concatenation,
/// and unquoted, unescaped shell operators end words.
/// Rule selection and remote replacement use these same boundaries.
pub fn completion_token(buffer: &str, cursor: usize) -> Option<CompletionToken<'_>> {
    buffer.get(..cursor)?;
    let mut start = 0;
    let mut end = buffer.len();
    let mut quote = None;
    let mut unfinished = false;
    let mut escaped = false;
    let mut decoded = String::new();
    let shell = buffer.trim_start().starts_with('!');
    let mut previous = None;
    let mut chars = buffer.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        let apostrophe = !shell && ch == '\'' && previous.is_some_and(char::is_alphanumeric);
        let within_word = apostrophe
            && chars
                .peek()
                .is_some_and(|&(_, next)| next.is_alphanumeric());
        let separator =
            ch.is_whitespace() || (shell && matches!(ch, ';' | '|' | '&' | '<' | '>' | '(' | ')'));
        if !escaped && (quote.is_none() || unfinished) && separator {
            quote = None;
            unfinished = false;
            if cursor <= index {
                end = index;
                break;
            }
            start = index + ch.len_utf8();
            decoded.clear();
        } else if escaped {
            if index < cursor {
                if quote == Some('"') && !matches!(ch, '$' | '`' | '"' | '\\' | '\n') {
                    decoded.push('\\');
                }
                if ch != '\n' {
                    decoded.push(ch);
                }
            }
            escaped = false;
        } else if ch == '\\' && quote != Some('\'') {
            escaped = true;
        } else if quote == Some(ch) && !within_word {
            quote = None;
        } else if quote.is_none() && matches!(ch, '\'' | '"') && !apostrophe {
            // In prose an unfinished quote still introduces a path, but
            // cannot make unrelated words part of that path.
            unfinished = !shell && !has_closing_quote(&buffer[index + 1..], ch);
            quote = Some(ch);
        } else if index < cursor {
            decoded.push(ch);
        }
        previous = Some(ch);
    }
    Some(CompletionToken {
        prefix: &buffer[start..cursor],
        suffix: &buffer[cursor..end],
        before: &buffer[..start],
        after: &buffer[end..],
        decoded,
    })
}

/// Look through only this quoted segment, respecting double-quote escapes.
fn has_closing_quote(rest: &str, quote: char) -> bool {
    let mut chars = rest.chars().peekable();
    let mut previous = quote;
    while let Some(ch) = chars.next() {
        let within_word = ch == '\''
            && previous.is_alphanumeric()
            && chars.peek().is_some_and(|next| next.is_alphanumeric());
        if ch == quote && !within_word {
            return true;
        }
        if quote == '"' && ch == '\\' {
            chars.next();
        }
        previous = ch;
    }
    false
}
