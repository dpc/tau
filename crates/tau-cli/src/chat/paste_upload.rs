//! Correlated blob transfers on the existing interactive UI connection.

mod attempt;
#[cfg(test)]
mod tests;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use attempt::Attempt;
use tau_proto::{BlobOp, BlobRequest, BlobRequestId, BlobResult, BlobValue, HarnessInputMessage};

use super::{WriterHandle, send_frame};

/// Bounded commands to the sole upload worker; no payload reaches the renderer.
enum Command {
    /// Start or explicitly retry the source owned by the frozen editor.
    Start {
        /// Local editor attempt identity.
        id: u64,
        /// Exact current UI session.
        session: tau_proto::SessionId,
        /// Normalized source, retained outside the editor buffer.
        text: tau_cli_term::PasteContent,
        /// Completion destination for this attachment only.
        handle: tau_cli_term::TermHandle,
    },
    /// Cancel only this transfer, not the UI connection or an agent prompt.
    Cancel,
    /// One matching directed result, admitted at most once per outstanding
    /// request.
    Result(BlobResult),
    /// Stop after the interactive transport has been closed.
    Shutdown,
}

/// Cloneable control and result-demultiplexing handle for one attachment.
#[derive(Clone)]
pub(super) struct PasteUpload {
    /// Bounded queue includes user controls and the sole correlated response.
    tx: mpsc::SyncSender<Command>,
    /// Exact currently outstanding wire request; take-on-delivery prevents
    /// floods.
    expected: Arc<Mutex<Option<BlobRequestId>>>,
    /// Monotonic cancellation watermark also invalidates queued starts.
    cancelled_through: Arc<AtomicU64>,
}

impl PasteUpload {
    /// Starts one worker using the existing writer, without another
    /// Hello/client.
    pub(super) fn spawn(writer: WriterHandle) -> (Self, JoinHandle<()>) {
        let (tx, rx) = mpsc::sync_channel(4);
        let expected = Arc::new(Mutex::new(None));
        let worker_expected = expected.clone();
        let cancelled_through = Arc::new(AtomicU64::new(0));
        let worker_cancelled = cancelled_through.clone();
        let worker = std::thread::spawn(move || run(writer, rx, worker_expected, worker_cancelled));
        (
            Self {
                tx,
                expected,
                cancelled_through,
            },
            worker,
        )
    }

    /// Starts a bounded paste or resumes the exact failed upload on explicit
    /// retry.
    pub(super) fn start(
        &self,
        session: tau_proto::SessionId,
        id: u64,
        text: Arc<str>,
        handle: tau_cli_term::TermHandle,
    ) {
        self.start_content(session, id, tau_cli_term::PasteContent::Text(text), handle);
    }

    /// Starts completed text or PNG bytes without rereading the clipboard on
    /// retry.
    pub(super) fn start_content(
        &self,
        session: tau_proto::SessionId,
        id: u64,
        text: tau_cli_term::PasteContent,
        handle: tau_cli_term::TermHandle,
    ) {
        if text.bytes().len() > 16 * 1024 * 1024 {
            handle.finish_paste_upload(id, Err("paste exceeds the 16 MiB blob limit".to_owned()));
            return;
        }
        if let Err(error) = self.tx.try_send(Command::Start {
            id,
            session,
            text,
            handle,
        }) {
            let command = match error {
                mpsc::TrySendError::Full(command) | mpsc::TrySendError::Disconnected(command) => {
                    command
                }
            };
            if let Command::Start { id, handle, .. } = command {
                handle.finish_paste_upload(
                    id,
                    Err("upload worker unavailable; retry after it settles".to_owned()),
                );
            }
        }
    }

    /// Requests best-effort Abort without closing the shared UI connection.
    pub(super) fn cancel(&self, id: u64) {
        self.cancelled_through.fetch_max(id, Ordering::Release);
        let _ = self.tx.try_send(Command::Cancel);
    }

    /// Demultiplexes one matching result directly, never into event
    /// presentation.
    pub(super) fn deliver(&self, result: BlobResult) {
        let mut expected = self.expected.lock().expect("paste correlation poisoned");
        if expected.as_ref() != Some(&result.request_id) {
            return;
        }
        *expected = None;
        // A full control queue fails via the fixed transfer deadline rather
        // than blocking the UI reader or retaining an unbounded
        // response suffix.
        let _ = self.tx.try_send(Command::Result(result));
    }

    /// Wakes the worker for joining after the transport shutdown unblocks
    /// writes.
    pub(super) fn stop(&self) {
        let _ = self.tx.send(Command::Shutdown);
    }
}

/// Allocates an independent wire correlation for each request, including
/// retries.
fn request(session: &tau_proto::SessionId, op: BlobOp) -> BlobRequest {
    BlobRequest {
        request_id: crate::ui_client::next_request_id("ui-paste")
            .parse()
            .expect("generated request identifier"),
        expected_session_id: session.clone(),
        op,
    }
}

/// Drives a single bounded transfer independently of terminal input and
/// rendering.
fn run(
    writer: WriterHandle,
    rx: mpsc::Receiver<Command>,
    expected: Arc<Mutex<Option<BlobRequestId>>>,
    cancelled_through: Arc<AtomicU64>,
) {
    let mut attempt: Option<Attempt> = None;
    loop {
        let command = match attempt.as_ref().filter(|attempt| !attempt.paused) {
            Some(attempt) => {
                rx.recv_timeout(attempt.deadline.saturating_duration_since(Instant::now()))
            }
            None => rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
        };
        if attempt
            .as_ref()
            .is_some_and(|current| current.id <= cancelled_through.load(Ordering::Acquire))
        {
            if let Some(current) = attempt.take() {
                current.abort(&writer);
            }
            *expected.lock().expect("paste correlation poisoned") = None;
        }
        match command {
            Ok(Command::Start {
                id,
                session,
                text,
                handle,
            }) => {
                if id <= cancelled_through.load(Ordering::Acquire) {
                    continue;
                }
                let resumable = attempt.as_ref().is_some_and(|old| {
                    old.paused && old.session == session && old.text.same_source(&text)
                });
                if !resumable {
                    if let Some(old) = attempt.take() {
                        old.abort(&writer);
                    }
                    attempt = Some(Attempt {
                        id,
                        session,
                        upload: Attempt::upload(&text, 0),
                        text,
                        handle: handle.clone(),
                        available: false,
                        paused: false,
                        deadline: Instant::now() + Duration::from_secs(60),
                        request: None,
                        blob_index: 0,
                        references: String::new(),
                    });
                }
                let current = attempt.as_mut().expect("started attempt");
                current.id = id;
                current.handle = handle;
                current.paused = false;
                current.deadline = Instant::now() + Duration::from_secs(60);
                current.send_next(&writer, &expected);
            }
            Ok(Command::Result(result)) => {
                let Some(current) = attempt.as_mut().filter(|current| {
                    !current.paused && current.request.as_ref() == Some(&result.request_id)
                }) else {
                    continue;
                };
                if Instant::now() >= current.deadline {
                    current.fail("upload timed out");
                } else if let Err(error) = current.accept(result) {
                    current.fail(error);
                } else if current.upload.descriptor().is_some() {
                    if let Some(references) = current.finish_blob() {
                        current
                            .handle
                            .finish_paste_upload(current.id, Ok(references));
                        attempt = None;
                    } else {
                        current.send_next(&writer, &expected);
                    }
                } else {
                    current.send_next(&writer, &expected);
                }
            }
            Ok(Command::Cancel) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => {
                *expected.lock().expect("paste correlation poisoned") = None;
                if let Some(current) = attempt.as_mut() {
                    current.fail("upload timed out");
                }
            }
            Ok(Command::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

/// Formats the editable reference for a single clipboard blob.
#[cfg(test)]
fn paste_reference(key: &tau_proto::BlobKey, content: &tau_cli_term::PasteContent) -> String {
    paste_reference_at(key, content, 0)
}

/// Formats untrusted per-use hints without permitting names to inject prompt
/// text. No filename is invented when the clipboard supplied none.
fn paste_reference_at(
    key: &tau_proto::BlobKey,
    content: &tau_cli_term::PasteContent,
    index: usize,
) -> String {
    let blob = content.blob(index).expect("validated blob index");
    let size = paste_size(blob.bytes.len());
    let reference = tau_proto::blob_reference(key);
    if let Some(filename) = blob.filename {
        let filename: String = filename
            .chars()
            .take(128)
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
                    ch
                } else {
                    '_'
                }
            })
            .collect();
        format!("{reference} (size: {size}, filename: {filename})")
    } else if let Some(mime_type) = blob.mime_type.map(tau_proto::bounded_blob_metadata) {
        format!("{reference} (size: {size}, mime_type: {mime_type})")
    } else {
        format!("{reference} (size: {size})")
    }
}

/// Displays the original byte count in binary units within the paste limit.
fn paste_size(bytes: usize) -> String {
    const KIB: usize = 1024;
    const MIB: usize = 1024 * KIB;
    let (unit, divisor) = match bytes {
        MIB.. => ("MiB", MIB),
        KIB.. => ("KiB", KIB),
        _ => return format!("{bytes} B"),
    };
    if bytes.is_multiple_of(divisor) {
        format!("{} {unit}", bytes / divisor)
    } else {
        format!("{:.1} {unit}", bytes as f64 / divisor as f64)
    }
}
