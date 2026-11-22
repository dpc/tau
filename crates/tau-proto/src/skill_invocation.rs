//! Presentation of the terminal's explicit skill command.

/// Split the literal `:skill name args` and `:skill:name args` spellings.
/// Parsing a command confers no authority to load or render a skill.
pub fn parse_user_skill_command(text: &str) -> Option<(&str, &str)> {
    let trimmed = text.trim_start();
    let rest = if let Some(rest) = trimmed.strip_prefix(":skill:") {
        rest
    } else {
        let rest = trimmed.strip_prefix(":skill")?;
        if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
            return None;
        }
        rest.trim_start()
    };
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    Some((&rest[..end], rest[end..].trim_start()))
}

/// For UI reconciliation only: compare the original command with the name and
/// argument suffix of a harness-authenticated expansion, ignoring the body.
pub fn matches_expansion(command: &str, text: &str, spans: &[crate::TrustedInternalSpan]) -> bool {
    let Some((name, args)) = parse_user_skill_command(command) else {
        return false;
    };
    let [span] = spans else {
        return false;
    };
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        || span.start != 0
        || span.envelope != Some(crate::SemanticEnvelope::Skill)
    {
        return false;
    }
    let Some((body, suffix)) = text.split_at_checked(span.end as usize) else {
        return false;
    };
    body.strip_prefix("<skill name=\"")
        .and_then(|header| header.strip_prefix(name))
        .is_some_and(|header| header.starts_with("\" location=\""))
        && if args.is_empty() {
            suffix.is_empty()
        } else {
            suffix.strip_prefix("\n\n") == Some(args)
        }
}
