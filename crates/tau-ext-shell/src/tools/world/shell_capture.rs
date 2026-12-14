//! VCR rejects unreadable or oversized side artifacts as a whole. Within an
//! admitted exec artifact the machine prefix is mandatory, but a missing or
//! corrupt rendering suffix only makes the temporary file unavailable.

use serde::{Deserialize, Serialize};
use tau_proto::{CborValue, ShellCapture, ToolOutput};

use super::{WorldShellOutcome, remove_field, vcr_failure};
use crate::display::ToolFailure;
use crate::shell_output_spool::{self, MAX_SAVED_OUTPUT_BYTES, SavedArtifact};
use crate::tools::shell::MAX_MODEL_SHELL_OUTPUT_BYTES;

// CBOR stores UTF-8 verbatim. Reserve space for map keys and length headers.
const MAX_PREFIX: usize = tau_proto::MAX_EXEC_CAPTURE_BYTES + MAX_MODEL_SHELL_OUTPUT_BYTES + 256;

/// Bound the combined publication without enlarging the direct artifact cap.
pub(super) fn side_limit(split: bool) -> tau_vcr::ByteLimit {
    tau_vcr::ByteLimit::new((MAX_SAVED_OUTPUT_BYTES + if split { MAX_PREFIX } else { 0 }) as u64)
}

/// Selected process data, independent of the differential terminal body.
#[derive(Deserialize)]
struct MachineData {
    /// Bounded ordered preview.
    captured_output: String,
    /// Decoded streams before rendering.
    shell_capture: ShellCapture,
}

/// Cassette metadata for the required prefix only.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct RecordedCapture {
    /// Offset of the optional rendered file.
    bytes: usize,
    /// Digest of the selected data including stream boundaries and flags.
    digest: [u8; 32],
}

impl RecordedCapture {
    /// Move selected data out of the size-limited YAML cassette.
    pub(super) fn bundle(
        result: &mut CborValue,
        side: &mut Option<Vec<u8>>,
    ) -> Result<Self, ToolFailure> {
        let data = tau_proto::cbor_field(result, "data")
            .ok_or_else(|| ToolFailure::new("missing selected exec shell data"))?;
        let mut content = Vec::new();
        ciborium::into_writer(data, &mut content).map_err(|_| invalid_capture())?;
        if content.len() > MAX_PREFIX {
            return Err(invalid_capture());
        }
        let capture = Self {
            bytes: content.len(),
            digest: *blake3::hash(&content).as_bytes(),
        };
        remove_field(result, "data");
        if let Some(rendering) = side {
            content.append(rendering);
        }
        *side = Some(content);
        Ok(capture)
    }

    /// Rebuild both views before replaying any updates. Never infer a file
    /// request from omissions in the ordered preview.
    pub(super) fn restore(
        &self,
        store: &tau_vcr::VcrStore,
        key: &str,
        outcome: &mut WorldShellOutcome,
    ) -> Result<(), ToolFailure> {
        let WorldShellOutcome::Finished {
            result,
            saved_output,
            ..
        } = outcome
        else {
            return Err(invalid_capture());
        };
        let content = store
            .get_side(
                key,
                &tau_vcr::ArtifactKind::new("shell-output").expect("static artifact kind"),
                side_limit(true),
            )
            .map_err(vcr_failure)?;
        let (prefix, rendering) = content
            .split_at_checked(self.bytes)
            .ok_or_else(invalid_capture)?;
        if self.bytes > MAX_PREFIX || blake3::hash(prefix).as_bytes() != &self.digest {
            return Err(invalid_capture());
        }
        let data: MachineData = ciborium::from_reader(prefix).map_err(|_| invalid_capture())?;
        if data.captured_output.len() > MAX_MODEL_SHELL_OUTPUT_BYTES {
            return Err(invalid_capture());
        }
        let output = ToolOutput::from_cbor(result).map_err(ToolFailure::new)?;
        let tail = output.body_text().to_owned();
        let mut retention = output.retention().cloned().unwrap_or_default();
        if data.shell_capture.truncated {
            retention.saved = Some(
                if let Some(saved) = saved_output
                    && rendering.len() <= MAX_SAVED_OUTPUT_BYTES
                    && rendering.len() as u64 == saved.bytes
                    && blake3::hash(rendering).as_bytes() == &saved.digest
                    && let Ok(text) = std::str::from_utf8(rendering)
                    && let Ok(file) = shell_output_spool::save(text, saved.incomplete)
                {
                    SavedArtifact::Available(file).facts()
                } else {
                    tau_proto::SavedArtifact::Unavailable
                },
            );
        }
        *result = output
            .body(data.captured_output)
            .stream_tail(tail)
            .shell_capture(data.shell_capture)
            .output_retention(retention)
            .into_cbor()
            .map_err(ToolFailure::new)?;
        Ok(())
    }
}

fn invalid_capture() -> ToolFailure {
    ToolFailure::new("invalid VCR exec shell capture")
}
