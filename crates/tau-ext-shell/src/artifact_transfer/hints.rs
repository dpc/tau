//! Per-use declared media hints and conservative local filename construction.

use super::*;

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
