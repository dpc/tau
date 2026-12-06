use std::fmt::Write as _;

use tau_proto::{BlobKey, ContextMessage, ExtensionName, InternalPromptContent};

/// Render compact and verbose headings, with the compact correlation ID
/// separate when the heading carries diagnostics.
pub(super) fn extension_headers(
    name: &ExtensionName,
    content: Option<&InternalPromptContent>,
) -> (String, String, Option<String>) {
    let name = tau_proto::visible_escape_metadata(name.as_str());
    let Some((kind, id, metadata)) = observation(content) else {
        let heading = format!("External `{name}` message");
        return (heading.clone(), heading, None);
    };
    let verbose = format!("External `{name}` {kind} [{id}]{metadata}");
    if metadata.is_empty() {
        (verbose.clone(), verbose, None)
    } else {
        (
            format!("External `{name}` {kind}{metadata}"),
            verbose,
            Some(format!("[{id}]")),
        )
    }
}

/// Recognize Avatar's attributed observations independently of its configured
/// extension alias. Use only a validated correlation ID and known diagnostics.
fn observation(content: Option<&InternalPromptContent>) -> Option<(&'static str, &str, String)> {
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

    let kind = match attr("type") {
        Some("utterance") => "transcript",
        Some("fast-preview") => "fast transcript",
        Some("slow-accurate") => "slow transcript",
        None => {
            let kind = match attr("recording_status")? {
                "ready" if BlobKey::parse(attr("recording_key")?).is_ok() => "recording ready",
                "unavailable" => "recording unavailable",
                _ => return None,
            };
            return Some((kind, id, String::new()));
        }
        _ => return None,
    };
    let metadata = transcript_metadata(message);
    match attr("speaker_verification") {
        Some("unverified") => {}
        // Current Avatar omits the legacy marker. Only change the heading when
        // it supplies new voice or pitch diagnostics.
        None if !metadata.is_empty() => {}
        _ => return None,
    }
    Some((kind, id, metadata))
}

/// Format each supplied diagnostic independently on the existing header row.
fn transcript_metadata(message: &ContextMessage) -> String {
    let mut suffix = String::new();
    for (key, label, unit) in [
        ("voice", "voice", ""),
        ("pitch_p10_hz", "p10", "Hz"),
        ("pitch_p50_hz", "p50", "Hz"),
        ("pitch_p90_hz", "p90", "Hz"),
    ] {
        if let Some((_, value)) = message
            .custom_attributes()
            .iter()
            .find(|(name, value)| *name == key && !value.is_empty())
        {
            let value = tau_proto::visible_escape_metadata(value);
            let _ = write!(suffix, " {label}={value}{unit}");
        }
    }
    suffix
}
