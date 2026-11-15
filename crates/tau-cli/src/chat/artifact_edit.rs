//! Local copy-on-edit over the existing admitted artifact transport.

use std::ffi::OsStr;
use std::fs::OpenOptions;
use std::io::Read as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tau_cli_term::ExternalProgramError;
use tau_proto::{ArtifactIdentity, ArtifactResult};

use super::WriterHandle;
use super::artifact_rpc::Rpc;

/// One attachment's synchronous editor transfers; replies arrive on the
/// independent socket reader while the input loop owns the editor invocation.
#[derive(Clone)]
pub(super) struct ArtifactEdit {
    /// Private transfer correlation, separate from clipboard discovery/uploads.
    rpc: Arc<Rpc>,
}

impl ArtifactEdit {
    /// Binds editing to the authenticated UI transport without a second Hello.
    pub(super) fn new(writer: WriterHandle, session: tau_proto::SessionId) -> Self {
        Self {
            rpc: Arc::new(Rpc::new(writer, session)),
        }
    }

    /// Routes only this editor's outstanding transfer response.
    pub(super) fn deliver(&self, result: ArtifactResult) -> Option<ArtifactResult> {
        self.rpc.deliver(result)
    }

    /// Revokes pending transfers when this attachment closes.
    pub(super) fn stop(&self) {
        self.rpc.stop();
    }

    /// Verifies the original before exposing a private local copy, then
    /// publishes exact modified bytes only after a successful editor exit.
    pub(super) fn edit(
        &self,
        args: &str,
        editor: impl FnOnce(&Path) -> Result<bool, ExternalProgramError>,
    ) -> Result<String, ExternalProgramError> {
        let key = tau_proto::parse_artifact_reference(args.trim())
            .map_err(|_| "usage: :artifact-edit KEY".to_owned())?;
        let (original, identity) = self
            .rpc
            .download(
                key,
                tau_proto::ArtifactSize::new(tau_proto::ARTIFACT_MAX_BYTES)
                    .expect("protocol maximum is a valid size"),
                transfer_deadline(),
                || true,
            )
            .map_err(ExternalProgramError::Command)?;
        let directory = tempfile::Builder::new()
            .prefix("tau-artifact-edit-")
            .tempdir()
            .map_err(|error| format!("could not create artifact edit directory: {error}"))?;
        let name = identity
            .filename()
            .and_then(|name| Path::new(name).file_name())
            .filter(|name| !name.to_string_lossy().chars().any(char::is_control))
            .unwrap_or_else(|| OsStr::new("artifact"));
        let path = directory.path().join(name);
        std::fs::write(&path, &original)
            .map_err(|error| format!("could not write artifact edit copy: {error}"))?;
        if !editor(&path)? {
            return Ok("Artifact edit cancelled; no new artifact created.".to_owned());
        }
        match self.publish_edit(&path, &original, &identity) {
            Ok(message) => Ok(message),
            Err(error) => {
                // Preserve work after a failed publication, unlike
                // cancellation.
                let _retained = directory.keep();
                Err(format!("{error}; edited file retained at {}", path.display()).into())
            }
        }
    }

    /// Compares actual bytes, not timestamps, before beginning any upload.
    fn publish_edit(
        &self,
        path: &Path,
        original: &[u8],
        identity: &ArtifactIdentity,
    ) -> Result<String, String> {
        let modified = read_edited(path)?;
        if modified == original {
            return Ok("Artifact unchanged; no new artifact created.".to_owned());
        }
        self.upload(modified, identity)
            .map(|reference| format!("Edited artifact: {reference}"))
    }

    /// Publishes a new metadata-bound identity and verifies the final
    /// descriptor.
    fn upload(&self, bytes: Vec<u8>, identity: &ArtifactIdentity) -> Result<String, String> {
        let mut upload = tau_client::ArtifactUpload::with_metadata(
            bytes,
            identity.filename().map(str::to_owned),
            identity.mime_type().map(str::to_owned),
        )
        .map_err(|_| "Edited artifact exceeds artifact limits".to_owned())?;
        let deadline = transfer_deadline();
        let result = (|| {
            while let Some(op) = upload.next_op() {
                let value = self.rpc.request(op, deadline, || true)?;
                upload
                    .accept(value)
                    .map_err(|_| "Artifact upload returned an invalid response")?;
            }
            Ok::<_, &str>(tau_proto::artifact_uri(
                &upload
                    .descriptor()
                    .expect("completed upload has a descriptor")
                    .key,
            ))
        })();
        if result.is_err()
            && let Some(abort) = upload.abort_op()
        {
            self.rpc.send_unobserved(abort);
        }
        result.map_err(str::to_owned)
    }
}

/// Each transfer gets a fresh budget; time spent in the editor consumes
/// neither.
fn transfer_deadline() -> Instant {
    Instant::now() + Duration::from_secs(50)
}

/// Bounds the edited result even when an editor replaces it with a larger file.
fn read_edited(path: &Path) -> Result<Vec<u8>, String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
        .map_err(|error| format!("could not open edited artifact: {error}"))?;
    if !file
        .metadata()
        .map_err(|error| format!("could not stat edited artifact: {error}"))?
        .is_file()
    {
        return Err("Edited artifact is not a regular file".to_owned());
    }
    let mut bytes = Vec::new();
    file.take(tau_proto::ARTIFACT_MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("could not read edited artifact: {error}"))?;
    if bytes.len() as u64 > tau_proto::ARTIFACT_MAX_BYTES {
        return Err("Edited artifact exceeds artifact limits".to_owned());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests;
