//! User-facing `:skill` command parsing and prompt expansion helpers.

pub(super) use tau_proto::skill_invocation::parse_user_skill_command;
pub(super) use tau_skills::MAX_SKILL_CONTENT_BYTES as MAX_USER_INVOKED_SKILL_BYTES;

use crate::discovery::DiscoveredSkillSource;

pub(crate) fn read_user_invoked_skill_body(
    source: &DiscoveredSkillSource,
) -> Result<tau_skills::PreparedSkillContent, String> {
    let loaded = match source {
        DiscoveredSkillSource::Catalog {
            path,
            address: None,
            ..
        } => tau_skills::read_skill_file_prefix(path, MAX_USER_INVOKED_SKILL_BYTES)
            .map_err(|error| error.to_string())?,
        DiscoveredSkillSource::Catalog {
            address: Some(_), ..
        } => return Err("skill requires an owner read".into()),
        DiscoveredSkillSource::BuiltIn { content } => {
            tau_skills::read_skill_text_prefix(content.as_ref(), MAX_USER_INVOKED_SKILL_BYTES)
        }
    };
    loaded.prepare_for_invocation()
}

pub(super) fn format_user_invoked_skill_prompt(
    name: &str,
    source: &DiscoveredSkillSource,
    body: &str,
    truncated_total_bytes: Option<u64>,
    args: &str,
) -> String {
    let location = source.label();
    let base_dir = match source {
        DiscoveredSkillSource::Catalog { path, .. } => path
            .parent()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| path.display().to_string()),
        DiscoveredSkillSource::BuiltIn { .. } => "<builtin>".to_owned(),
    };
    let mut prompt = format!(
        "<skill name=\"{}\" location=\"{}\">\nReferences are relative to {}.\n\n{}",
        xml_attr_escape(name),
        xml_attr_escape(&location),
        base_dir,
        body
    );
    if let Some(total_bytes) = truncated_total_bytes {
        prompt.push_str(&format!(
            "\n\n[skill content truncated at {MAX_USER_INVOKED_SKILL_BYTES} bytes; file has {total_bytes} bytes]"
        ));
    }
    prompt.push_str("\n</skill>");
    if !args.is_empty() {
        prompt.push_str("\n\n");
        prompt.push_str(args);
    }
    prompt
}

fn xml_attr_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests;
