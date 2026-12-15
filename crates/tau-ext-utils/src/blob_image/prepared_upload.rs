//! Upload exactly the prepared encoded image, retaining metadata but no second
//! inline copy while the directed transfer is pending.

use tau_client::BlobUpload;
use tau_proto::{
    BlobError, BlobOp, BlobValue, ImageContent, ImageReference, ToolResult, ToolResultContentPart,
};

use crate::read_image::MAX_ENCODED_BYTES;

/// A bounded prepared payload and its terminal metadata awaiting durable
/// upload.
pub(super) struct PreparedImageUpload {
    /// Live Begin/Write/Finalize state machine.
    upload: BlobUpload,
    /// Original causal result with its inline content removed during transfer.
    result: ToolResult,
    /// Empty inline image metadata, or None for audio.
    raster: Option<ImageContent>,
}

impl PreparedImageUpload {
    /// Takes one bounded prepared image without retaining a second inline copy.
    pub(super) fn new(mut result: ToolResult) -> Result<Self, BlobError> {
        if result.provider_content.len() != 1 {
            return Err(BlobError::Invalid);
        }
        let (bytes, mime, raster) = match result.provider_content.pop() {
            Some(ToolResultContentPart::Image(mut image)) => {
                let data = std::mem::take(&mut image.data);
                (data, image.media_type.mime_type(), Some(image))
            }
            Some(ToolResultContentPart::Audio(audio)) => {
                let mime = tau_proto::audio_mime_type(&audio.data).ok_or(BlobError::Invalid)?;
                (audio.data, mime, None)
            }
            _ => return Err(BlobError::Invalid),
        };
        if bytes.is_empty() || MAX_ENCODED_BYTES < bytes.len() {
            return Err(BlobError::Invalid);
        }
        Ok(Self {
            upload: BlobUpload::with_metadata(bytes.to_vec(), None, Some(mime.into()))?,
            result,
            raster,
        })
    }

    /// Returns the next bounded directed operation without advancing state.
    pub(super) fn next_op(&self) -> Option<BlobOp> {
        self.upload.next_op()
    }

    /// Verifies the correlated response, including final prepared size and
    /// digest.
    pub(super) fn accept(&mut self, value: BlobValue) -> Result<(), BlobError> {
        self.upload.accept(value)
    }

    /// Returns best-effort cancellation; committed shared bytes are never
    /// deleted.
    pub(super) fn abort_op(&self) -> Option<BlobOp> {
        self.upload.abort_op()
    }

    /// Reports whether a late Begin can still allocate an unknown server
    /// upload.
    pub(super) fn awaiting_allocation(&self) -> bool {
        self.upload.abort_op().is_none()
    }

    /// Reports verified publication without allocating another outgoing chunk.
    pub(super) fn is_complete(&self) -> bool {
        self.upload.descriptor().is_some()
    }

    /// Produces reference-only typed content only after verified Finalize
    /// success.
    pub(super) fn into_result(mut self) -> Result<ToolResult, BlobError> {
        let blob = self
            .upload
            .descriptor()
            .cloned()
            .ok_or(BlobError::Invalid)?;
        self.result.provider_content = vec![match self.raster {
            Some(image) => ToolResultContentPart::ImageReference(ImageReference {
                blob,
                media_type: image.media_type,
                width: image.width,
                height: image.height,
                detail: image.detail,
            }),
            None => ToolResultContentPart::AudioReference(tau_proto::AudioReference { blob }),
        }];
        Ok(self.result)
    }
}
