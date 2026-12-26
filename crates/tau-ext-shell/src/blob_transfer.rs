//! Shell-facing blob transfer state and off-loop filesystem preparation.

use std::collections::{HashMap, VecDeque};
#[cfg(unix)]
use std::fs::OpenOptions;
use std::fs::{self, File};
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tau_client::{BlobClient, BlobDownload, BlobUpload};
use tau_proto::{
    BLOB_MAX_BYTES, BlobError, BlobReference, BlobRequestId, BlobResult, CborValue, Event,
    HarnessOutputMessage, ToolCancelled, ToolError, ToolResult, ToolResultKind, ToolStarted,
    ToolUseBlob,
};

use crate::Output;
use crate::display::{ToolFailure, ok_display};
use crate::scheduler::{Continuation, EnqueueError, WorkMeta, WorkPriority, WorkScheduler};
use crate::tool_lifecycle::ToolLifecycle;
use crate::tools::{EXPORT_TOOL_NAME, IMPORT_TOOL_NAME};

mod buffer_budget;
mod failure;
mod hints;
#[cfg(test)]
mod tests;

use self::failure::Failure;

/// Maximum verified import bytes waiting for or executing local temp writes.
const IMPORT_WRITE_BYTES_LIMIT: u64 = BLOB_MAX_BYTES;
/// Covers all scheduler-queued and running blob jobs without blocking them.
const BLOB_COMMAND_LIMIT: usize = 96;
/// Allow short bursts to drain without extending tool admission indefinitely.
const BUFFER_WAIT: Duration = Duration::from_secs(2);

/// Startup policy and capacity obtained together before preparation begins.
pub(crate) struct Preparation {
    /// Limits used to compute the charge and to prepare local inputs.
    limits: tau_blob::Limits,
    /// Original-byte capacity held until the transfer finishes.
    reservation: buffer_budget::Reservation,
    /// Imports retain their scheduler slot for the final private write.
    continuation: Option<Continuation>,
}

/// Cloneable worker-side entry point for preparing blob operations.
#[derive(Clone)]
pub(crate) struct BlobTransferControl {
    /// Aggregate buffers charged before any original allocation.
    buffers: buffer_budget::BufferBudget,
    /// Effective startup directory and original-byte policy.
    limits: Arc<Mutex<tau_blob::Limits>>,
    /// Bounded nonblocking completion queue consumed by the main loop.
    queue: Arc<Mutex<VecDeque<Command>>>,
    /// Manual-loop wake handle installed after startup.
    waker: Arc<Mutex<Option<tau_client::ManualRuntimeWaker>>>,
}

/// Main-loop-owned blob transfers and exact request correlation.
pub(crate) struct BlobTransferManager {
    /// Typed nonblocking RPC writer, absent only in direct state-machine tests.
    client: Option<BlobClient>,
    /// Immutable current session used for exact request admission.
    session: Option<tau_proto::SessionId>,
    /// Worker-side control handle.
    control: BlobTransferControl,
    /// Active transfers by tool call.
    transfers: HashMap<tau_proto::ToolCallId, Transfer>,
    /// Exactly one outstanding request mapped back to its transfer.
    requests: HashMap<BlobRequestId, tau_proto::ToolCallId>,
    /// Independent byte budget for imported originals moved into shell workers.
    import_write_budget: ImportWriteBudget,
    #[cfg(test)]
    /// Deterministically rejects the next ordinary transfer operation in tests.
    reject_next_request: bool,
}

/// One off-loop preparation or finalization completion.
enum Command {
    /// A local regular file has been read and bounded.
    StartExport {
        /// Whether the original encodes a directory rather than a regular file.
        directory: bool,
        /// Original invocation identity.
        invoke: ToolStarted,
        /// Lifecycle retained until the terminal is flushed.
        lifecycle: ToolLifecycle,
        /// Live upload state.
        upload: BlobUpload,
        /// Release capacity after dropping the original.
        reservation: Option<buffer_budget::Reservation>,
    },
    /// A key has been validated and is ready to open.
    StartImport {
        /// Original invocation identity.
        invoke: ToolStarted,
        /// Lifecycle retained until the terminal is flushed.
        lifecycle: ToolLifecycle,
        /// Verified download state.
        download: BlobDownload,
        /// Queue capacity for finalization.
        continuation: Option<Continuation>,
        /// Release capacity after dropping the original.
        reservation: Option<buffer_budget::Reservation>,
    },
    /// Imported bytes have been written to a private local temporary file.
    ImportWritten {
        /// Owning tool call retained by the main-loop transfer.
        call_id: tau_proto::ToolCallId,
        /// Descriptor size from the verified download.
        size: u64,
        /// Completed local path or filesystem failure.
        result: Result<RetainedTemp, Failure>,
        /// Cancellation can retire the transfer before the worker stops. Drop
        /// this after the result so barriers also join unreported-file cleanup.
        dispatch: Option<Arc<crate::response_order::Dispatch>>,
    },
}

/// Main-loop transfer state.
enum Transfer {
    /// Upload of one already-read original.
    Export {
        /// Whether the original encodes a directory rather than a regular file.
        directory: bool,
        /// Original invocation identity.
        invoke: ToolStarted,
        /// Lifecycle retained until terminal publication.
        lifecycle: ToolLifecycle,
        /// Live typed upload helper.
        upload: BlobUpload,
        /// Bounded backoff retained with the transfer, even between ops.
        retry: tau_client::RetryBackoff,
        /// Release capacity after dropping the original.
        reservation: Option<buffer_budget::Reservation>,
    },
    /// Download of one validated key.
    Import {
        /// Original invocation identity.
        invoke: ToolStarted,
        /// Lifecycle retained until terminal publication.
        lifecycle: ToolLifecycle,
        /// Verified typed download helper.
        download: BlobDownload,
        /// Backoff shared across all reads and Close.
        retry: tau_client::RetryBackoff,
        /// Queue capacity for finalization.
        continuation: Option<Continuation>,
        /// Release capacity after dropping the original.
        reservation: Option<buffer_budget::Reservation>,
    },
    /// Verified bytes are being written to a private local temporary file.
    ImportWriting {
        /// Verified input link and its original filename.
        source: ToolUseBlob,
        /// Original invocation identity.
        invoke: ToolStarted,
        /// Lifecycle retained until terminal publication.
        lifecycle: ToolLifecycle,
        /// Cancellation observed directly by the off-loop writer.
        cancel: Arc<AtomicBool>,
    },
}

/// Shared explicit admission budget for imported bytes owned by write jobs.
#[derive(Clone, Default)]
struct ImportWriteBudget {
    /// Bytes currently retained by queued or running import writers.
    used: Arc<Mutex<u64>>,
}

/// Reservation that releases imported-byte admission on every worker exit path.
struct ImportWriteReservation {
    /// Shared budget counter.
    budget: ImportWriteBudget,
    /// Bytes charged by this job.
    bytes: u64,
}

/// Retained private temp that unlinks itself unless a reported tool result
/// takes it.
struct RetainedTemp {
    /// Original/extraction capacity remains charged until result publication.
    reservation: Option<buffer_budget::Reservation>,
    /// Directory trees need recursive cleanup rather than unlink.
    directory: bool,
    /// Private parent owned independently of the returned file's kind/path.
    cleanup_parent: Option<PathBuf>,
    /// Verified immutable declaration returned with the imported path.
    mime_type: Option<String>,
    /// Owned path removed on drop until successfully published to the caller.
    path: Option<PathBuf>,
}

impl BlobTransferManager {
    /// Installs the harness-owned immutable startup byte policy.
    pub(crate) fn configure_limits(&mut self, limits: tau_proto::BlobLimits) {
        *self.control.limits.lock().expect("blob limits poisoned") = tau_blob::Limits {
            stored_bytes: limits.stored_bytes.get(),
            expanded_bytes: limits.expanded_bytes.get(),
        };
    }
    /// Creates the production transfer manager.
    pub(crate) fn new(client: BlobClient) -> Self {
        let waker = Arc::new(Mutex::new(None));
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        Self {
            client: Some(client),
            session: None,
            control: BlobTransferControl {
                queue,
                waker,
                limits: Arc::new(Mutex::new(tau_blob::Limits::default())),
                buffers: Default::default(),
            },
            transfers: HashMap::new(),
            requests: HashMap::new(),
            import_write_budget: ImportWriteBudget::default(),
            #[cfg(test)]
            reject_next_request: false,
        }
    }

    /// Creates a manager that reports Blob RPC unavailable in direct tests.
    #[cfg(any(test, feature = "echo-agent"))]
    pub(crate) fn unavailable() -> Self {
        let waker = Arc::new(Mutex::new(None));
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        Self {
            client: None,
            session: None,
            control: BlobTransferControl {
                queue,
                waker,
                limits: Arc::new(Mutex::new(tau_blob::Limits::default())),
                buffers: Default::default(),
            },
            transfers: HashMap::new(),
            requests: HashMap::new(),
            import_write_budget: ImportWriteBudget::default(),
            #[cfg(test)]
            reject_next_request: false,
        }
    }

    /// Returns the worker-side transfer control.
    pub(crate) fn control(&self) -> BlobTransferControl {
        self.control.clone()
    }

    /// Installs the manual-loop wake handle used after worker completions.
    pub(crate) fn install_waker(&self, waker: tau_client::ManualRuntimeWaker) {
        *self.control.waker.lock().expect("blob waker poisoned") = Some(waker);
    }

    /// Binds blob requests to the runtime's immutable current session.
    pub(crate) fn bind_session(&mut self, session: tau_proto::SessionId) {
        self.session = Some(session);
    }

    /// Drains bounded worker completions without filesystem I/O on the main
    /// loop.
    pub(crate) fn drain(&mut self, scheduler: &WorkScheduler, output: &Output) {
        loop {
            let command = self
                .control
                .queue
                .lock()
                .expect("blob command queue poisoned")
                .pop_front();
            let Some(command) = command else {
                break;
            };
            match command {
                Command::StartExport {
                    reservation,
                    directory,
                    invoke,
                    lifecycle,
                    upload,
                } => {
                    if lifecycle.effect_cancel_requested() {
                        report_cancelled(output, invoke, lifecycle);
                        continue;
                    }
                    let call_id = invoke.call_id.clone();
                    self.transfers.insert(
                        call_id.clone(),
                        Transfer::Export {
                            reservation,
                            directory,
                            invoke,
                            lifecycle,
                            upload,
                            retry: tau_client::RetryBackoff::default(),
                        },
                    );
                    self.start_next(&call_id, output);
                }
                Command::StartImport {
                    reservation,
                    invoke,
                    lifecycle,
                    download,
                    continuation,
                } => {
                    if lifecycle.effect_cancel_requested() {
                        report_cancelled(output, invoke, lifecycle);
                        continue;
                    }
                    let call_id = invoke.call_id.clone();
                    self.transfers.insert(
                        call_id.clone(),
                        Transfer::Import {
                            retry: Default::default(),
                            reservation,
                            invoke,
                            lifecycle,
                            download,
                            continuation,
                        },
                    );
                    self.start_next(&call_id, output);
                }
                Command::ImportWritten {
                    call_id,
                    size,
                    result,
                    dispatch: _dispatch,
                } => {
                    let Some(Transfer::ImportWriting {
                        source,
                        invoke,
                        lifecycle,
                        cancel,
                    }) = self.transfers.remove(&call_id)
                    else {
                        drop(result);
                        continue;
                    };
                    if cancel.load(Ordering::Acquire) || lifecycle.effect_cancel_requested() {
                        drop(result);
                        report_cancelled(output, invoke, lifecycle);
                        continue;
                    }
                    match result {
                        Ok(mut temp) => {
                            let mut entries = vec![
                                text_entry(
                                    "kind",
                                    if temp.directory { "directory" } else { "file" }.to_owned(),
                                ),
                                text_entry("path", temp.path().display().to_string()),
                                int_entry("size", size),
                            ];
                            if let Some(mime_type) = &temp.mime_type {
                                entries.push(text_entry("mime_type", mime_type.clone()));
                            }
                            let reported =
                                report_result(output, &invoke, CborValue::Map(entries), source);
                            if reported {
                                let _ = temp.publish();
                            }
                        }
                        Err(message) => report_error(output, &invoke, message),
                    }
                    lifecycle.finish();
                }
            }
        }
        let _ = scheduler;
    }

    /// Returns the earliest parked transfer retry, if any.
    pub(crate) fn retry_deadline(&self) -> Option<Instant> {
        self.transfers
            .values()
            .filter_map(|transfer| match transfer {
                Transfer::Export { retry, .. } | Transfer::Import { retry, .. } => retry.deadline(),
                _ => None,
            })
            .min()
    }

    /// Sends due retries without blocking the shell loop or the blob worker.
    pub(crate) fn retry_due(&mut self, now: Instant, output: &Output) {
        let due: Vec<_> = self
            .transfers
            .iter_mut()
            .filter_map(|(call_id, transfer)| match transfer {
                Transfer::Export { retry, .. } | Transfer::Import { retry, .. } => {
                    retry.take_due(now).then(|| call_id.clone())
                }
                _ => None,
            })
            .collect();
        for call_id in due {
            self.start_next(&call_id, output);
        }
    }

    /// Accepts one exact correlated, bounded Blob response.
    pub(crate) fn handle_result(
        &mut self,
        result: BlobResult,
        scheduler: &WorkScheduler,
        output: &Output,
    ) {
        let frame = HarnessOutputMessage::BlobResult(Box::new(result.clone()));
        let frame_fits = tau_proto::blob_frame_fits(&frame);
        let Some(call_id) = self.requests.remove(&result.request_id) else {
            return;
        };
        let Some(mut transfer) = self.transfers.remove(&call_id) else {
            return;
        };
        if !frame_fits {
            self.best_effort_release(&transfer);
            finish_error(
                output,
                transfer,
                "blob response exceeded the complete frame limit".to_owned(),
            );
            return;
        }
        let value = match result.result {
            Ok(value) => value,
            // A correlated Busy leaves the next transfer op unchanged. Keep the
            // bytes and any live transfer ID, and let other requests make
            // progress.
            Err(BlobError::Busy)
                if let Transfer::Export { retry, .. } | Transfer::Import { retry, .. } =
                    &mut transfer =>
            {
                if retry.schedule(Instant::now()) {
                    self.transfers.insert(call_id, transfer);
                } else {
                    self.best_effort_release(&transfer);
                    finish_error(
                        output,
                        transfer,
                        "blob storage is still busy after retries; let other blob operations finish before retrying this tool call".to_owned(),
                    );
                }
                return;
            }
            Err(error) => {
                self.best_effort_release(&transfer);
                finish_error(output, transfer, blob_error_message(error));
                return;
            }
        };
        let accepted = match &mut transfer {
            Transfer::Export { upload, .. } => upload.accept(value),
            Transfer::Import { download, .. } => download.accept(value),
            Transfer::ImportWriting { .. } => Err(BlobError::Invalid),
        };
        if let Err(error) = accepted {
            self.best_effort_release(&transfer);
            finish_error(output, transfer, blob_error_message(error));
            return;
        }
        match transfer {
            Transfer::Export {
                reservation: _reservation,
                directory,
                invoke,
                lifecycle,
                upload,
                retry: _,
            } if upload.descriptor().is_some() => {
                let descriptor = upload.descriptor().expect("checked descriptor");
                let entries = vec![
                    text_entry(
                        "kind",
                        if directory { "directory" } else { "file" }.to_owned(),
                    ),
                    text_entry("blob", descriptor.key.to_string()),
                ];
                report_result(output, &invoke, CborValue::Map(entries), descriptor.into());
                lifecycle.finish();
            }
            Transfer::Import {
                retry: _,
                reservation: buffer_reservation,
                invoke,
                lifecycle,
                download,
                continuation,
            } if download.next_op().is_none() => {
                let descriptor = download
                    .descriptor()
                    .expect("completed download descriptor");
                let source = descriptor.into();
                let identity = descriptor.identity.clone();
                let size = download
                    .into_bytes()
                    .map(|bytes| (bytes.len() as u64, bytes));
                match size {
                    Ok((size, bytes)) => {
                        let reservation = match self.import_write_budget.reserve(size) {
                            Ok(reservation) => reservation,
                            Err(message) => {
                                report_error(output, &invoke, message);
                                lifecycle.finish();
                                return;
                            }
                        };
                        let tx = self.control.clone();
                        let limits = *tx.limits.lock().expect("blob limits poisoned");
                        let call_id = invoke.call_id.clone();
                        let cancel = Arc::new(AtomicBool::new(false));
                        self.transfers.insert(
                            call_id.clone(),
                            Transfer::ImportWriting {
                                source,
                                invoke: invoke.clone(),
                                lifecycle: lifecycle.clone(),
                                cancel: Arc::clone(&cancel),
                            },
                        );
                        let worker = lifecycle.clone();
                        let job = move || {
                            #[cfg(test)]
                            worker.test_pause_after_dequeue();
                            let result = write_import(&bytes, &cancel, limits, &identity);
                            drop(bytes);
                            let result = result.map(|mut temp| {
                                temp.reservation = buffer_reservation;
                                temp
                            });
                            drop(reservation);
                            let _ = tx.send(Command::ImportWritten {
                                call_id,
                                size,
                                result,
                                dispatch: worker.response_dispatch(),
                            });
                        };
                        let enqueue = if let Some(continuation) = continuation {
                            continuation.enqueue(
                                invoke.call_id.clone(),
                                invoke.agent_id.clone(),
                                job,
                            )
                        } else {
                            scheduler.enqueue(
                                WorkPriority::Cheap,
                                WorkMeta {
                                    call_id: Some(invoke.call_id.clone()),
                                    agent_id: Some(invoke.agent_id.clone()),
                                    queued_bytes: 0,
                                },
                                job,
                            )
                        };
                        if let Err(error) = enqueue {
                            self.transfers.remove(&invoke.call_id);
                            report_error(output, &invoke, error.message);
                            lifecycle.finish();
                        }
                    }
                    Err(error) => {
                        report_error(output, &invoke, blob_error_message(error));
                        lifecycle.finish();
                    }
                }
            }
            transfer => {
                self.transfers.insert(call_id.clone(), transfer);
                self.start_next(&call_id, output);
            }
        }
    }

    /// Cancels one active transfer and submits Close/Abort best-effort.
    pub(crate) fn cancel(&mut self, call_id: &tau_proto::ToolCallId, output: &Output) {
        self.requests.retain(|_, owner| owner != call_id);
        let Some(transfer) = self.transfers.remove(call_id) else {
            return;
        };
        if let Transfer::ImportWriting { cancel, .. } = &transfer {
            cancel.store(true, Ordering::Release);
        }
        self.best_effort_release(&transfer);
        let (invoke, lifecycle) = transfer.parts();
        report_cancelled(output, invoke, lifecycle);
    }

    /// Drops all correlation and submits transfer release best-effort.
    pub(crate) fn shutdown(&mut self) {
        let transfers = self
            .transfers
            .drain()
            .map(|(_, transfer)| transfer)
            .collect::<Vec<_>>();
        self.requests.clear();
        for transfer in &transfers {
            if let Transfer::ImportWriting { cancel, .. } = transfer {
                cancel.store(true, Ordering::Release);
            }
            self.best_effort_release(transfer);
        }
        for transfer in transfers {
            transfer.parts().1.finish();
        }
    }

    fn start_next(&mut self, call_id: &tau_proto::ToolCallId, output: &Output) {
        let Some(transfer) = self.transfers.get(call_id) else {
            return;
        };
        let op = match transfer {
            Transfer::Export { upload, .. } => upload.next_op(),
            Transfer::Import { download, .. } => download.next_op(),
            Transfer::ImportWriting { .. } => None,
        };
        let Some(op) = op else {
            return;
        };
        #[cfg(test)]
        let result = if std::mem::take(&mut self.reject_next_request) {
            Err(tau_client::ClientError::Overloaded)
        } else {
            self.start_request(op)
        };
        #[cfg(not(test))]
        let result = self.start_request(op);
        match result {
            Ok(request_id) => {
                self.requests.insert(request_id, call_id.clone());
            }
            Err(error) => {
                if let Some(transfer) = self.transfers.remove(call_id) {
                    self.best_effort_release(&transfer);
                    finish_error(output, transfer, format!("blob request failed: {error}"));
                }
            }
        }
    }

    fn start_request(
        &self,
        op: tau_proto::BlobOp,
    ) -> Result<BlobRequestId, tau_client::ClientError> {
        let client = self
            .client
            .as_ref()
            .ok_or(tau_client::ClientError::InvalidBlobRequest)?;
        let session = self
            .session
            .clone()
            .ok_or(tau_client::ClientError::InvalidBlobRequest)?;
        client.start_request(session, op)
    }

    fn best_effort_release(&self, transfer: &Transfer) {
        let Some(client) = &self.client else {
            return;
        };
        let Some(session) = self.session.clone() else {
            return;
        };
        let op = match transfer {
            Transfer::Export { upload, .. } => upload.abort_op(),
            Transfer::Import { download, .. } => download.close_op(),
            Transfer::ImportWriting { .. } => None,
        };
        if let Some(op) = op {
            let _ = client.start_request(session, op);
        }
    }
}

impl BlobTransferControl {
    /// Park preparation in the bounded shell queue until capacity is available.
    /// Import writers remain runnable even when every reservation is held.
    pub(crate) fn enqueue_preparation(
        &self,
        scheduler: &WorkScheduler,
        meta: WorkMeta,
        needs_finalization: bool,
        job: impl FnOnce(Option<Preparation>) + Send + 'static,
    ) -> Result<(), EnqueueError> {
        let limits = *self.limits.lock().expect("blob limits poisoned");
        let buffers = self.buffers.clone();
        let wake = scheduler.eligibility_wake();
        scheduler.enqueue_when_ready(
            meta,
            Instant::now() + BUFFER_WAIT,
            needs_finalization,
            move || {
                buffers.try_reserve(
                    limits.stored_bytes.max(limits.expanded_bytes),
                    Some(wake.clone()),
                )
            },
            move |reservation, continuation| {
                job(reservation.map(|reservation| Preparation {
                    limits,
                    reservation,
                    continuation,
                }));
            },
        )
    }

    /// Begin local preparation after admission, or finish the call if the
    /// buffer wait expired. Returns true on handoff to the blob runtime.
    pub(crate) fn dispatch_preparation(
        &self,
        preparation: Option<Preparation>,
        invoke: ToolStarted,
        lifecycle: ToolLifecycle,
        workdir: &Path,
        output: &Output,
    ) -> bool {
        let Some(preparation) = preparation else {
            if lifecycle.claim_terminal_before_effect() {
                report_error(
                    output,
                    &invoke,
                    "blob buffer capacity is still busy; let other blob transfers finish"
                        .to_owned(),
                );
            }
            return false;
        };
        if !lifecycle.start_effect() {
            return false;
        }
        output.report_initial(&invoke);
        self.prepare_reserved(preparation, invoke, lifecycle, workdir, output)
    }

    #[cfg(test)]
    pub(crate) fn prepare(
        &self,
        invoke: ToolStarted,
        lifecycle: ToolLifecycle,
        workdir: &Path,
        output: &Output,
    ) -> bool {
        let limits = *self.limits.lock().expect("blob limits poisoned");
        let reservation = self
            .buffers
            .try_reserve(limits.stored_bytes.max(limits.expanded_bytes), None)
            .expect("uncontended direct test preparation");
        self.prepare_reserved(
            Preparation {
                limits,
                reservation,
                continuation: None,
            },
            invoke,
            lifecycle,
            workdir,
            output,
        )
    }

    fn prepare_reserved(
        &self,
        Preparation {
            limits,
            reservation,
            continuation,
        }: Preparation,
        invoke: ToolStarted,
        lifecycle: ToolLifecycle,
        workdir: &Path,
        output: &Output,
    ) -> bool {
        let failure_invoke = invoke.clone();
        let command = if invoke.tool_name == EXPORT_TOOL_NAME {
            prepare_export_with_limits(invoke, lifecycle, workdir, limits)
        } else if invoke.tool_name == IMPORT_TOOL_NAME {
            prepare_import_with_limit(invoke, lifecycle, limits.stored_bytes)
                .map_err(|(invoke, lifecycle, message)| (invoke, lifecycle, message.into()))
        } else {
            return false;
        };
        match command {
            Ok(mut command) => {
                match &mut command {
                    Command::StartExport {
                        reservation: slot, ..
                    } => *slot = Some(reservation),
                    Command::StartImport {
                        reservation: slot,
                        continuation: finish,
                        ..
                    } => {
                        *slot = Some(reservation);
                        *finish = continuation;
                    }
                    Command::ImportWritten { .. } => unreachable!("preparation starts transfers"),
                }
                if self.send(command).is_ok() {
                    true
                } else {
                    report_error(
                        output,
                        &failure_invoke,
                        "blob completion capacity is busy; retry this tool call".to_owned(),
                    );
                    false
                }
            }
            Err((invoke, lifecycle, failure)) => {
                // Directory packing can stop on cancellation before the
                // main loop has a transfer to cancel.
                if lifecycle.effect_cancel_requested() {
                    report_cancelled_terminal(output, invoke);
                } else {
                    report_error(output, &invoke, failure);
                }
                false
            }
        }
    }

    fn send(&self, command: Command) -> Result<(), Box<Command>> {
        {
            let mut queue = self.queue.lock().expect("blob command queue poisoned");
            if queue.len() >= BLOB_COMMAND_LIMIT {
                return Err(Box::new(command));
            }
            queue.push_back(command);
        }
        if let Some(waker) = self.waker.lock().expect("blob waker poisoned").as_ref() {
            waker.wake();
        }
        Ok(())
    }
}

impl Transfer {
    fn parts(self) -> (ToolStarted, ToolLifecycle) {
        match self {
            Self::Export {
                invoke, lifecycle, ..
            }
            | Self::Import {
                invoke, lifecycle, ..
            }
            | Self::ImportWriting {
                invoke, lifecycle, ..
            } => (invoke, lifecycle),
        }
    }
}

#[expect(
    clippy::result_large_err,
    reason = "the error retains the exact invocation and lifecycle needed for one terminal"
)]
#[cfg(test)]
fn prepare_export(
    invoke: ToolStarted,
    lifecycle: ToolLifecycle,
    workdir: &Path,
) -> Result<Command, (ToolStarted, ToolLifecycle, Failure)> {
    prepare_export_with_limits(invoke, lifecycle, workdir, tau_blob::Limits::default())
}

#[expect(
    clippy::result_large_err,
    reason = "the error retains the exact invocation and lifecycle needed for one terminal"
)]
fn prepare_export_with_limits(
    invoke: ToolStarted,
    lifecycle: ToolLifecycle,
    workdir: &Path,
    limits: tau_blob::Limits,
) -> Result<Command, (ToolStarted, ToolLifecycle, Failure)> {
    let Some(path) = tau_proto::cbor_text_field(&invoke.arguments, "path") else {
        return Err((invoke, lifecycle, "path must be a string".to_owned().into()));
    };
    let path = absolute_path(workdir, &path);
    let mut file = open_export_file(&path).map_err(|error| {
        (
            invoke.clone(),
            lifecycle.clone(),
            format!("failed to open {}: {error}", path.display()).into(),
        )
    })?;
    let metadata = file.metadata().map_err(|error| {
        (
            invoke.clone(),
            lifecycle.clone(),
            format!("failed to inspect {}: {error}", path.display()).into(),
        )
    })?;
    let directory = metadata.is_dir();
    if !metadata.is_file() && !directory {
        return Err((
            invoke,
            lifecycle,
            "export path is not a regular file or directory"
                .to_owned()
                .into(),
        ));
    }
    if !directory
        && tau_proto::cbor_text_field(&invoke.arguments, "mime_type").as_deref()
            == Some(tau_blob::DIRECTORY_MIME)
    {
        return Err((
            invoke,
            lifecycle,
            "directory MIME is reserved for directory exports"
                .to_owned()
                .into(),
        ));
    }
    let bytes = if directory {
        tau_blob::pack(&path, limits, || lifecycle.effect_cancel_requested())
            .map_err(|error| Failure::io(error, || format!("failed to read {}", path.display())))
    } else {
        read_export_file(&mut file, &path, metadata.len(), limits.stored_bytes)
    }
    .map_err(|failure| (invoke.clone(), lifecycle.clone(), failure))?;
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .map(bounded_hint);
    let mime_type = if directory {
        Some(tau_blob::DIRECTORY_MIME.to_owned())
    } else {
        hints::export_mime(&invoke, filename.as_deref())
    };
    let upload =
        BlobUpload::with_metadata(bytes, filename.clone(), mime_type).map_err(|error| {
            (
                invoke.clone(),
                lifecycle.clone(),
                blob_error_message(error).into(),
            )
        })?;
    Ok(Command::StartExport {
        reservation: None,
        directory,
        invoke,
        lifecycle,
        upload,
    })
}

fn read_export_file(
    file: &mut File,
    path: &Path,
    size: u64,
    limit: u64,
) -> Result<Vec<u8>, Failure> {
    if limit < size {
        return Err(Failure::stored(limit, size, false));
    }
    let mut bytes = Vec::with_capacity(size as usize);
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| Failure::io(error, || format!("failed to read {}", path.display())))?;
    if bytes.len() as u64 > limit {
        return Err(Failure::stored(limit, bytes.len() as u64, true));
    }
    Ok(bytes)
}

/// Opens an export source without waiting for a FIFO writer on Unix.
#[cfg(unix)]
fn open_export_file(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
}

/// Opens an export source with the platform's ordinary read-only behavior.
#[cfg(not(unix))]
fn open_export_file(path: &Path) -> std::io::Result<File> {
    File::open(path)
}

#[expect(
    clippy::result_large_err,
    reason = "the error retains the exact invocation and lifecycle needed for one terminal"
)]
fn prepare_import_with_limit(
    invoke: ToolStarted,
    lifecycle: ToolLifecycle,
    max_bytes: u64,
) -> Result<Command, (ToolStarted, ToolLifecycle, String)> {
    let Some(key) = tau_proto::cbor_field(&invoke.arguments, "key") else {
        return Err((invoke, lifecycle, "key must be a string".to_owned()));
    };
    let key = key
        .deserialized::<BlobReference>()
        .map_err(|_| {
            (
                invoke.clone(),
                lifecycle.clone(),
                "invalid-blob-reference".to_owned(),
            )
        })?
        .into_key();
    Ok(Command::StartImport {
        reservation: None,
        continuation: None,
        invoke,
        lifecycle,
        download: BlobDownload::with_max_bytes(
            key,
            tau_proto::BlobSize::new(max_bytes).expect("validated startup limit"),
        ),
    })
}

fn write_private_temp(
    bytes: &[u8],
    cancel: &AtomicBool,
    mime: Option<&str>,
) -> Result<RetainedTemp, String> {
    let extension = hints::import_extension(bytes, mime);
    let mut temp = tempfile::Builder::new()
        .prefix("tau-blob-")
        .suffix(&format!(".{extension}"))
        .tempfile()
        .map_err(|error| format!("failed to create private import file: {error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|error| format!("failed to secure import file: {error}"))?;
    }
    temp.write_all(bytes)
        .and_then(|()| temp.as_file().sync_all())
        .map_err(|error| format!("failed to write imported original: {error}"))?;
    let (_, path) = temp
        .keep()
        .map_err(|error| format!("failed to retain imported original: {}", error.error))?;
    if cancel.load(Ordering::Acquire) {
        let _ = fs::remove_file(&path);
        return Err("blob import was cancelled".to_owned());
    }
    Ok(RetainedTemp {
        path: Some(path),
        directory: false,
        cleanup_parent: None,
        mime_type: None,
        reservation: None,
    })
}

fn write_import(
    bytes: &[u8],
    cancel: &AtomicBool,
    limits: tau_blob::Limits,
    identity: &tau_proto::BlobIdentity,
) -> Result<RetainedTemp, Failure> {
    if bytes.len() as u64 > limits.stored_bytes {
        return Err(Failure::stored(
            limits.stored_bytes,
            bytes.len() as u64,
            false,
        ));
    }
    if identity.mime_type() == Some(tau_blob::DIRECTORY_MIME) {
        let temp = tau_blob::unpack(bytes, limits, || cancel.load(Ordering::Acquire)).map_err(
            |error| Failure::io(error, || "failed to extract directory blob".to_owned()),
        )?;
        Ok(RetainedTemp {
            path: Some(temp.keep()),
            directory: true,
            cleanup_parent: None,
            mime_type: identity.mime_type().map(str::to_owned),
            reservation: None,
        })
    } else {
        let mut temp = if let Some(name) = identity.filename().filter(|name| safe_import_name(name))
        {
            write_named_temp(bytes, cancel, name, identity.mime_type())?
        } else {
            write_private_temp(bytes, cancel, identity.mime_type())?
        };
        temp.mime_type = identity.mime_type().map(str::to_owned);
        Ok(temp)
    }
}

/// Names are a single portable component, never traversal or path authority.
fn safe_import_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name.len() <= tau_proto::BLOB_METADATA_BYTES
        && !name
            .chars()
            .any(|c| c == '/' || c == '\\' || c == ':' || c.is_control())
}

/// Creates a named mode-0600 file inside a fresh private mode-0700 parent.
fn write_named_temp(
    bytes: &[u8],
    cancel: &AtomicBool,
    name: &str,
    mime: Option<&str>,
) -> Result<RetainedTemp, String> {
    let parent = tempfile::Builder::new()
        .prefix("tau-blob-")
        .tempdir()
        .map_err(|error| format!("failed to create private import directory: {error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(parent.path(), fs::Permissions::from_mode(0o700))
            .map_err(|error| format!("failed to secure import directory: {error}"))?;
    }
    let path = parent.path().join(name);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    // An unusable basename is metadata, not a reason to lose the payload.
    let mut file = match options.open(&path) {
        Ok(file) => file,
        Err(_) => return write_private_temp(bytes, cancel, mime),
    };
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|error| format!("failed to write imported original: {error}"))?;
    if cancel.load(Ordering::Acquire) {
        return Err("blob import was cancelled".to_owned());
    }
    Ok(RetainedTemp {
        reservation: None,
        directory: false,
        path: Some(path),
        cleanup_parent: Some(parent.keep()),
        mime_type: None,
    })
}

fn finish_error(output: &Output, transfer: Transfer, message: String) {
    let (invoke, lifecycle) = transfer.parts();
    report_error(output, &invoke, message);
    lifecycle.finish();
}

fn report_result(
    output: &Output,
    invoke: &ToolStarted,
    result: CborValue,
    blob: ToolUseBlob,
) -> bool {
    let mut display = ok_display(
        tau_proto::cbor_text_field(&result, "path").unwrap_or_else(|| invocation_args(invoke)),
    );
    display.stats.bytes =
        tau_proto::cbor_int_field(&result, "size").and_then(|size| u64::try_from(size).ok());
    let reference = tau_proto::cbor_text_field(&result, "blob")
        .or_else(|| tau_proto::cbor_text_field(&invoke.arguments, "key"));
    if blob.filename.as_deref() == Some(display.args.as_str()) {
        display.args.clear();
    }
    display.blobs.push(blob);
    display.payload = reference.map(|reference| tau_proto::ToolUsePayload::Text {
        text: format!("blob: {reference}"),
    });
    output
        .report_tool_terminal(Event::ToolResult(ToolResult {
            captured_output: None,
            presentation: Default::default(),
            call_id: invoke.call_id.clone(),
            tool_name: invoke.tool_name.clone(),
            tool_type: tau_proto::ToolType::Function,
            result,
            provider_content: Vec::new(),
            kind: ToolResultKind::Final,
            display: Some(display),
            originator: invoke.originator.clone(),
        }))
        .is_ok()
}

fn report_error(output: &Output, invoke: &ToolStarted, failure: impl Into<Failure>) {
    let (message, details) = failure.into().presentation();
    let display = ToolFailure::new(&message)
        .with_args(invocation_args(invoke))
        .display;
    let _ = output.report_tool_terminal(Event::ToolError(ToolError {
        captured_output: None,
        presentation: Default::default(),
        call_id: invoke.call_id.clone(),
        tool_name: invoke.tool_name.clone(),
        tool_type: tau_proto::ToolType::Function,
        message: "blob-transfer-failed".to_owned(),
        details: Some(details.into_cbor().expect("valid blob transfer diagnostic")),
        display: Some(*display),
        originator: invoke.originator.clone(),
    }));
}

fn report_cancelled(output: &Output, invoke: ToolStarted, lifecycle: ToolLifecycle) {
    report_cancelled_terminal(output, invoke);
    lifecycle.finish();
}

fn report_cancelled_terminal(output: &Output, invoke: ToolStarted) {
    let display = tau_proto::ToolUseState {
        args: invocation_args(&invoke),
        status: tau_proto::ToolUseStatus::Warning,
        status_text: "cancelled".to_owned(),
        ..Default::default()
    };
    let _ = output.report_tool_terminal(Event::ToolCancelled(ToolCancelled {
        output: None,
        captured_output: None,
        presentation: Default::default(),
        call_id: invoke.call_id,
        tool_name: invoke.tool_name,
        tool_type: tau_proto::ToolType::Function,
        display: Some(display),
    }));
}

/// Keeps the source path or blob reference visible through every terminal.
fn invocation_args(invoke: &ToolStarted) -> String {
    crate::tools::initial_display(invoke)
        .map(|display| display.args)
        .unwrap_or_default()
}

fn blob_error_message(error: BlobError) -> String {
    match error {
        BlobError::Permission => {
            "blob storage is unavailable; a persistent harness state root is required".to_owned()
        }
        BlobError::SessionMismatch => "blob request session no longer matches".to_owned(),
        BlobError::Invalid => "blob request or response was invalid".to_owned(),
        BlobError::Busy => "blob storage is busy; retry this tool call".to_owned(),
        BlobError::NotFound => "blob was not found".to_owned(),
        BlobError::Unavailable => "blob or transfer is unavailable".to_owned(),
        BlobError::Integrity => "blob size or digest verification failed".to_owned(),
        BlobError::Io => "blob storage I/O failed".to_owned(),
    }
}

fn absolute_path(workdir: &Path, path: &str) -> PathBuf {
    let path = PathBuf::from(path);
    if path.is_absolute() {
        path
    } else {
        workdir.join(path)
    }
}

fn bounded_hint(value: &str) -> String {
    tau_proto::bounded_blob_metadata(value)
}

fn text_entry(name: &str, value: String) -> (CborValue, CborValue) {
    (CborValue::Text(name.to_owned()), CborValue::Text(value))
}

fn int_entry(name: &str, value: u64) -> (CborValue, CborValue) {
    (
        CborValue::Text(name.to_owned()),
        CborValue::Integer(i64::try_from(value).unwrap_or(i64::MAX).into()),
    )
}

impl ImportWriteBudget {
    /// Reserves bounded bytes before moving an original into a scheduler job.
    fn reserve(&self, bytes: u64) -> Result<ImportWriteReservation, String> {
        let mut used = self.used.lock().expect("import write budget poisoned");
        let next = used.saturating_add(bytes);
        if IMPORT_WRITE_BYTES_LIMIT < next {
            return Err("blob import write capacity is busy; retry this tool call".to_owned());
        }
        *used = next;
        Ok(ImportWriteReservation {
            budget: self.clone(),
            bytes,
        })
    }
}

impl Drop for ImportWriteReservation {
    fn drop(&mut self) {
        let mut used = self
            .budget
            .used
            .lock()
            .expect("import write budget poisoned");
        *used = used.saturating_sub(self.bytes);
    }
}

impl RetainedTemp {
    /// Borrows the private path while the guard still owns cleanup.
    fn path(&self) -> &Path {
        self.path.as_deref().expect("retained temp path")
    }

    /// Transfers cleanup ownership to the successful tool result.
    fn publish(&mut self) -> PathBuf {
        self.cleanup_parent.take();
        self.path.take().expect("retained temp path")
    }
}

impl Drop for RetainedTemp {
    fn drop(&mut self) {
        if let Some(parent) = self.cleanup_parent.take() {
            let _ = fs::remove_dir_all(parent);
            return;
        }
        if let Some(path) = self.path.take() {
            if self.directory {
                let _ = fs::remove_dir_all(path);
            } else {
                let _ = fs::remove_file(path);
            }
        }
    }
}
