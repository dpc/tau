//! Nonblocking correlated blob RPC for manual loops and worker producers.

use std::sync::atomic::{AtomicU64, Ordering};

use tau_proto::{BlobOp, BlobRequest, BlobRequestId, HarnessInputMessage, SessionId};

use crate::{ClientError, ClientHandle};

/// Cloneable outbound blob client; the caller's normal loop owns responses.
///
/// Unlike synchronous extension-data reads this helper does not borrow or steal
/// runtime input. Match `HarnessOutputMessage::BlobResult.request_id` in
/// the existing loop so cancellation, disconnect, and other calls remain
/// responsive.
#[derive(Clone)]
pub struct BlobClient {
    /// Existing transport writer with its normal startup and frame bounds.
    handle: ClientHandle,
}

impl BlobClient {
    /// Reuses an already configured runtime's outbound handle.
    #[must_use]
    pub fn new(handle: ClientHandle) -> Self {
        Self { handle }
    }

    /// Sends one exact-session bounded request and returns its correlation id.
    ///
    /// A transport timeout or disconnect leaves the outcome unknown. A matching
    /// Write can be repeated while its upload is live. An explicit repeat
    /// export after an unknown Finalize starts with a fresh Begin and available
    /// bytes. Check availability before expensive generation in a possibly
    /// memory-only harness.
    pub fn start_request(
        &self,
        session: SessionId,
        op: BlobOp,
    ) -> Result<BlobRequestId, ClientError> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let request_id =
            BlobRequestId::parse(format!("blob-{}", NEXT.fetch_add(1, Ordering::Relaxed)))
                .map_err(|_| ClientError::InvalidBlobRequest)?;
        let request = BlobRequest {
            request_id: request_id.clone(),
            expected_session_id: session,
            op,
        };
        if !request.is_bounded() {
            return Err(ClientError::InvalidBlobRequest);
        }
        let message = HarnessInputMessage::BlobRequest(request);
        if !tau_proto::blob_frame_fits(&message) {
            return Err(ClientError::InvalidBlobRequest);
        }
        self.handle.send_detached(message)?;
        Ok(request_id)
    }
}
