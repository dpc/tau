//! Per-use declared media hints and conservative local filename construction.

use super::*;

/// Chooses a suffix for an unnamed import without changing its metadata.
pub(super) fn import_extension(bytes: &[u8], mime: Option<&str>) -> &'static str {
    mime.and_then(tau_artifact::filename_extension)
        .or_else(|| {
            let inferred = tau_client::ArtifactMedia::select(bytes, None).ok()?;
            tau_artifact::filename_extension(&inferred.mime)
        })
        .unwrap_or("bin")
}

/// Returns an explicit bounded declaration, otherwise an extension hint.
pub(super) fn export_mime(invoke: &ToolStarted, filename: Option<&str>) -> Option<String> {
    tau_proto::cbor_text_field(&invoke.arguments, "mime_type")
        .filter(|value| !value.trim().is_empty())
        .map(|value| bounded_hint(&value))
        .or_else(|| {
            let extension = filename?.rsplit_once('.')?.1;
            // Keep the existing zstd hint until mime_guess includes it.
            if extension.eq_ignore_ascii_case("zst") {
                return Some("application/zstd".to_owned());
            }
            mime_guess::from_ext(extension)
                .first_raw()
                .map(str::to_owned)
        })
}
