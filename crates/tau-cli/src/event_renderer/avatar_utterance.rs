use std::fmt::Write as _;

use tau_proto::{BlobKey, ContextMessage, ExtensionName};

/// Render an extension prompt, with the compact correlation ID separate when
/// the heading carries diagnostics.
pub(super) fn extension_message(
    name: &ExtensionName,
    message: Option<&ContextMessage>,
    text: &str,
) -> (String, String, Option<String>) {
    let name = tau_proto::visible_escape_metadata(name.as_str());
    let Some(observation) = message.and_then(observation) else {
        let heading = format!("External `{name}` message");
        return (heading.clone(), format!("{heading}:\n{text}"), None);
    };
    let Observation {
        kind,
        id,
        metadata,
        recording,
    } = observation;
    let heading = format!("External `{name}` {kind} [{id}]{metadata}");
    let (mut compact, detail) = if metadata.is_empty() {
        (heading.clone(), None)
    } else {
        (
            format!("External `{name}` {kind}{metadata}"),
            Some(format!("[{id}]")),
        )
    };
    let mut verbose = format!("{heading}:\n");
    if let Some(key) = recording {
        // Keep the copyable token out of the width-adaptive heading.
        let reference = tau_proto::blob_reference(&key);
        let _ = write!(compact, "\n{reference}");
        let _ = writeln!(verbose, "{reference}");
    }
    verbose.push_str(text);
    (compact, verbose, detail)
}

struct Observation<'a> {
    /// Transcript variant or recording update.
    kind: &'static str,
    /// Correlation ID provided by Avatar.
    id: &'a str,
    /// Formatted voice and pitch diagnostics.
    metadata: String,
    /// Validated key supplied by this observation.
    recording: Option<BlobKey>,
}

/// Recognize Avatar's attributed observations independently of its configured
/// extension alias. Use only validated IDs and keys, and known diagnostics.
fn observation(message: &ContextMessage) -> Option<Observation<'_>> {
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
            let (kind, recording) = match attr("recording_status")? {
                "ready" => (
                    "recording ready",
                    Some(BlobKey::parse(attr("recording_key")?).ok()?),
                ),
                "unavailable" => ("recording unavailable", None),
                _ => return None,
            };
            return Some(Observation {
                kind,
                id,
                metadata: String::new(),
                recording,
            });
        }
        _ => return None,
    };
    let metadata = transcript_metadata(message);
    let recording = attr("recording").and_then(|value| BlobKey::parse(value).ok());
    match attr("speaker_verification") {
        Some("unverified") => {}
        // Current Avatar omits the legacy marker.
        None if !metadata.is_empty() || recording.is_some() => {}
        _ => return None,
    }
    Some(Observation {
        kind,
        id,
        metadata,
        recording,
    })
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
