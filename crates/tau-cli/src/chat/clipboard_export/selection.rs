//! Byte-preserving clipboard policy, local to this UI invocation.

use tau_cli_term::ClipboardFileName;
use tau_client::BlobMedia;

use super::command::Mode;
use crate::blob_file::{file_name, infer};

/// Resolved terminal operation after complete original verification.
pub(super) enum Selection {
    /// Native MIME bytes (including ordinary text), not a desktop file.
    Raw(BlobMedia),
    /// Dedicated copied-file operation with a safe local basename.
    File(ClipboardFileName),
}

impl Selection {
    /// Resolves explicit intent first. Verified recorded basenames can name
    /// files, and recorded media may refine a generated suffix without
    /// influencing export mode or authorizing a path.
    pub(super) fn select(
        mode: Mode,
        bytes: &[u8],
        identity: &tau_proto::BlobIdentity,
        started_at: jiff::Timestamp,
    ) -> Result<Self, &'static str> {
        let mode = match mode {
            Mode::Raw(Some(mime)) => {
                return BlobMedia::select(bytes, Some(&mime)).map(Self::Raw);
            }
            Mode::File(Some(name)) => return Ok(Self::File(name)),
            mode => mode,
        };
        let media = infer(bytes)?;
        let directory = identity.mime_type() == Some(tau_blob::DIRECTORY_MIME);
        let native = media.plain_alias
            || matches!(
                media.mime.as_str(),
                "image/png" | "image/jpeg" | "image/gif" | "image/webp"
            );
        if matches!(mode, Mode::Raw(_)) || (matches!(mode, Mode::Auto) && native && !directory) {
            return Ok(Self::Raw(media));
        }
        file_name(identity, &media, || {
            format!(
                "clipboard-paste-{}",
                started_at.strftime("%Y-%m-%d_%H_%M_%S")
            )
        })
        .map(Self::File)
    }
}

#[cfg(test)]
mod tests;
