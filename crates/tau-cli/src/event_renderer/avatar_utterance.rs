use tau_proto::{BlobKey, ExtensionName, InternalPromptContent};

/// Render an attributed heading, with correlation metadata for recognized data.
pub(super) fn extension_header(
    name: &ExtensionName,
    content: Option<&InternalPromptContent>,
) -> String {
    let name = tau_proto::visible_escape_metadata(name.as_str());
    match label(content) {
        Some((kind, id)) => format!("External `{name}` {kind} [{id}]"),
        None => format!("External `{name}` message"),
    }
}

/// Recognize Avatar's attributed observations independently of its configured
/// extension alias. Return only fixed labels and a validated correlation ID.
fn label(content: Option<&InternalPromptContent>) -> Option<(&'static str, &str)> {
    let Some(InternalPromptContent::Data(message)) = content else {
        return None;
    };
    let attr = |key| {
        message
            .custom_attributes()
            .iter()
            .find_map(|(name, value)| (name == key).then_some(value))
    };
    let id = attr("utterance_id")?;
    if !matches!(id.len(), 8 | 32) || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }

    let kind = match (attr("type"), attr("speaker_verification")) {
        (Some("utterance"), Some("unverified")) => "transcript",
        (Some("fast-preview"), Some("unverified")) => "fast transcript",
        (Some("slow-accurate"), Some("unverified")) => "slow transcript",
        (None, _) => match attr("recording_status")? {
            "ready" if BlobKey::parse(attr("recording_key")?).is_ok() => "recording ready",
            "unavailable" => "recording unavailable",
            _ => return None,
        },
        _ => return None,
    };
    Some((kind, id))
}
