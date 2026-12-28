//! One private, bounded request/response bridge on the admitted UI connection.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::Instant;

use tau_proto::{
    BlobOp, BlobRequest, BlobRequestId, BlobResult, BlobValue, HarnessInputMessage, SessionId,
};

use super::{WriterHandle, send_frame};

/// Mixed-version UIs may attach, but must not send unknown directed blob
/// frames.
pub(super) fn supported(version: Option<tau_proto::ProtocolVersion>) -> bool {
    version.is_some_and(|version| version.major == tau_proto::PROTOCOL_VERSION.major)
}

/// Off-loop RPC helper with at most one retained result.
pub(super) struct Rpc {
    /// Existing UI output stream; never another Hello or weaker authority path.
    writer: WriterHandle,
    /// Exact immutable attachment session.
    session: SessionId,
    /// One correlation and at most one result, published before notification.
    expected: Mutex<Option<(BlobRequestId, Option<BlobResult>)>>,
    /// Revocation shared with attachment teardown.
    alive: AtomicBool,
    /// Coalesced result, stop, and raw reservation retirement notification.
    pub(super) wake: mpsc::SyncSender<()>,
    /// Sole worker's event wait; predicates are checked after consuming a wake.
    receiver: Mutex<mpsc::Receiver<()>>,
}

impl Rpc {
    /// Binds a request bridge to one authenticated UI transport and session.
    pub(super) fn new(writer: WriterHandle, session: SessionId) -> Self {
        let (wake, receiver) = mpsc::sync_channel(1);
        Self {
            writer,
            session,
            expected: Mutex::new(None),
            alive: AtomicBool::new(true),
            wake,
            receiver: Mutex::new(receiver),
        }
    }

    /// Indicates whether attachment teardown has revoked new work.
    pub(super) fn alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    /// Revokes requests and releases any retained response destination.
    pub(super) fn stop(&self) {
        self.alive.store(false, Ordering::Release);
        *self.expected.lock().expect("clipboard RPC correlation") = None;
        let _ = self.wake.try_send(());
    }

    /// Takes a matching result once, leaving unrelated callers' responses
    /// intact.
    pub(super) fn deliver(&self, result: BlobResult) -> Option<BlobResult> {
        let mut expected = self.expected.lock().expect("clipboard RPC correlation");
        if expected
            .as_ref()
            .is_some_and(|(id, reply)| *id == result.request_id && reply.is_none())
        {
            expected.as_mut().expect("matched correlation").1 = Some(result);
            let _ = self.wake.try_send(());
            None
        } else {
            Some(result)
        }
    }

    /// Sends and awaits one bounded request off-loop with revocable authority.
    pub(super) fn request(
        &self,
        op: BlobOp,
        deadline: Instant,
        live: impl Fn() -> bool,
    ) -> Result<BlobValue, &'static str> {
        if !self.alive() || !live() {
            return Err("Blob request cancelled");
        }
        if Instant::now() >= deadline {
            return Err("Blob request timed out");
        }
        let request = self.frame(op);
        *self.expected.lock().expect("clipboard RPC correlation") =
            Some((request.request_id.clone(), None));
        let result = (|| {
            send_frame(&self.writer, &HarnessInputMessage::BlobRequest(request))
                .map_err(|_| "Blob transport disconnected")?;
            let receiver = self.receiver.lock().expect("clipboard RPC waiter");
            loop {
                if !self.alive() || !live() {
                    return Err("Blob request cancelled");
                }
                if Instant::now() >= deadline {
                    return Err("Blob request timed out");
                }
                let response = {
                    let mut expected = self.expected.lock().expect("clipboard RPC correlation");
                    if expected.as_ref().is_some_and(|(_, reply)| reply.is_some()) {
                        expected.take().and_then(|(_, reply)| reply)
                    } else {
                        None
                    }
                };
                if let Some(result) = response {
                    return result
                        .result
                        .map_err(|_| "Blob unavailable or request rejected");
                }
                // Notifications are buffered/coalesced only after predicate
                // publication. A wake arriving between the checks and wait
                // remains pending; no periodic liveness polling is needed.
                match receiver.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                    Ok(()) => {}
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        return Err("Blob request timed out");
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        return Err("Blob transport disconnected");
                    }
                }
            }
        })();
        *self.expected.lock().expect("clipboard RPC correlation") = None;
        result
    }

    /// Verifies the entire original and acknowledges Close before exposing
    /// bytes.
    pub(super) fn download(
        &self,
        key: tau_proto::BlobKey,
        max_bytes: tau_proto::BlobSize,
        deadline: Instant,
        live: impl Fn() -> bool,
    ) -> Result<(Vec<u8>, tau_proto::BlobIdentity), String> {
        let mut download = tau_client::BlobDownload::with_max_bytes(key.clone(), max_bytes);
        let result = (|| {
            while let Some(op) = download.next_op() {
                let is_open = matches!(op, BlobOp::Open { .. });
                let value = self.request(op, deadline, &live)?;
                // Still pass the response to the verifier so it retains Close
                // authority even when the original exceeds this consumer's cap.
                let exceeded = match &value {
                    BlobValue::Opened { read, descriptor }
                        if is_open
                            && tau_proto::blob_identifier(read)
                            && descriptor.key == key
                            && descriptor.size.get() > max_bytes.get() =>
                    {
                        Some(descriptor.size.get())
                    }
                    _ => None,
                };
                if let Err(error) = download.accept(value) {
                    if let Some(size) = exceeded {
                        return Err(format!(
                            "Blob exceeds size limit ({size} > {} bytes)",
                            max_bytes.get()
                        ));
                    }
                    return Err(match error {
                        tau_proto::BlobError::Integrity => {
                            "Blob download failed integrity verification"
                        }
                        _ => "Blob download returned an invalid response",
                    }
                    .to_owned());
                }
            }
            Ok::<_, String>(())
        })();
        if let Err(error) = result {
            if let Some(close) = download.close_op() {
                self.send_unobserved(close);
            }
            return Err(error);
        }
        let identity = download
            .descriptor()
            .expect("completed download has descriptor")
            .identity
            .clone();
        download
            .into_bytes()
            .map(|bytes| (bytes, identity))
            .map_err(|_| "Blob download was not verified and closed".to_owned())
    }

    /// Best-effort close on cancellation; the harness also expires/disconnects
    /// reads.
    pub(super) fn send_unobserved(&self, op: BlobOp) {
        if self.alive() {
            let _ = send_frame(
                &self.writer,
                &HarnessInputMessage::BlobRequest(self.frame(op)),
            );
        }
    }

    fn frame(&self, op: BlobOp) -> BlobRequest {
        BlobRequest {
            request_id: crate::ui_client::next_request_id("ui-blob")
                .parse()
                .expect("generated blob correlation"),
            expected_session_id: self.session.clone(),
            op,
        }
    }
}
