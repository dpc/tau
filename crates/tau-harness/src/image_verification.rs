//! Bounded worker-side media verification and reference admission.

mod completed;
mod owner;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub(crate) use completed::ImageVerificationCompleted;
pub(crate) use owner::ImageVerificationOwner;
use tau_proto::{BlobError, ToolResult, ToolResultContentPart};

use crate::blob_store::BlobStore;

/// Named worker cuts used by deterministic I/O/cancellation tests.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ImageVerificationCut {
    /// Exact agent deletion exclusion has been acquired, before CAS access.
    Guarded,
    /// Busy returned and physical custody ended before the retry.
    #[cfg(test)]
    Retry,
    /// Actual media was validated, while scoped agent custody is held.
    Validated,
    /// All occurrences have been verified, before custody ends and completion
    /// is delivered.
    Finished,
}

/// Immutable typed output awaiting verification; opaque provider data is never
/// searched for references.
pub(crate) enum ImageVerificationTerminal {
    /// An authorized tool result.
    Tool(Box<ToolResult>),
    /// A structurally validated generic standalone replacement.
    Standalone {
        /// Runtime terminal owner; no provider output crosses the worker queue.
        prompt_id: tau_proto::AgentPromptId,
        /// Every typed per-use reference from the validated window.
        references: Vec<ToolResultContentPart>,
    },
}

impl ImageVerificationTerminal {
    /// Visits typed references without retaining decoded media or deduplicating
    /// per-use metadata checks.
    fn references(&self) -> Vec<&ToolResultContentPart> {
        let parts: Vec<_> = match self {
            Self::Tool(result) => result.provider_content.iter().collect(),
            Self::Standalone { references, .. } => return references.iter().collect(),
        };
        parts
            .into_iter()
            .filter(|part| part.is_media_reference())
            .collect()
    }
}

/// One immutable terminal awaiting bounded verification.
pub(crate) struct ImageVerificationRequest {
    /// Runtime/source/lease authority, rechecked again on completion.
    pub(crate) owner: ImageVerificationOwner,
    /// Causal output whose references must become safe before publication.
    pub(crate) terminal: ImageVerificationTerminal,
    /// Exact logical request identity and sticky cancellation state.
    pub(crate) live: Arc<AtomicBool>,
}

impl ImageVerificationRequest {
    /// Rejects malformed or overlarge requests without starting filesystem
    /// work.
    pub(crate) fn validate_shape(&self) -> Result<(), BlobError> {
        if let ImageVerificationTerminal::Tool(result) = &self.terminal
            && (result.tool_type != tau_proto::ToolType::Function
                || result.kind != tau_proto::ToolResultKind::Final
                || !matches!(
                    result.provider_content.as_slice(),
                    [part] if part.is_media_reference()
                ))
        {
            return Err(BlobError::Invalid);
        }
        let references = self.terminal.references();
        if references.is_empty() {
            return Err(BlobError::Invalid);
        }
        // Bound one verification batch independently of lifetime history.
        let mut bytes = 0_u64;
        for reference in references {
            bytes = bytes.saturating_add(reference.encoded_media_bytes());
            if bytes > 128 * 1024 * 1024 {
                return Err(BlobError::Invalid);
            }
            tau_core::validate_provider_media(reference).map_err(|_| BlobError::Invalid)?;
        }
        Ok(())
    }

    /// Verifies actual media under scoped Agent then CAS
    /// custody. No scope or decoded bytes may escape into the completion queue.
    pub(crate) fn verify(
        &self,
        store: &BlobStore,
        connection_live: &AtomicBool,
        cut: impl Fn(ImageVerificationCut),
    ) -> Result<(), BlobError> {
        self.validate_shape()?;
        let alive = || self.live.load(Ordering::Acquire) && connection_live.load(Ordering::Acquire);
        if !alive() {
            return Err(BlobError::Unavailable);
        }
        self.owner
            .lease
            .with_agent_io_guard(|_| {
                cut(ImageVerificationCut::Guarded);
                if !alive() {
                    return Err(BlobError::Unavailable);
                }
                for reference in self.terminal.references() {
                    if !alive() {
                        return Err(BlobError::Unavailable);
                    }
                    let bytes = store.verified_image_bytes(
                        reference.descriptor().ok_or(BlobError::Invalid)?,
                        &alive,
                    )?;
                    if !alive() {
                        return Err(BlobError::Unavailable);
                    }
                    let media = reference
                        .resolved(Arc::from(bytes))
                        .ok_or(BlobError::Invalid)?;
                    tau_core::validate_provider_media(&media).map_err(|_| BlobError::Invalid)?;
                    cut(ImageVerificationCut::Validated);
                    if !alive() {
                        return Err(BlobError::Unavailable);
                    }
                }
                cut(ImageVerificationCut::Finished);
                if !alive() {
                    return Err(BlobError::Unavailable);
                }
                Ok(())
            })
            .map_err(|_| BlobError::Unavailable)?
    }
}
