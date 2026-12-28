//! Blob download, bounded preparation, and policy-selected prepared upload.

mod prepared_upload;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use prepared_upload::PreparedImageUpload;
use tau_client::{BlobClient, BlobDownload, ClientHandle};
use tau_proto::{
    BlobError, BlobKey, BlobReference, BlobRequestId, BlobResult, CborValue, Event,
    HarnessOutputMessage, PROGRESS_INDICATOR_TEXT, ToolCallId, ToolCancelled, ToolError,
    ToolProgress, ToolResult, ToolResultKind, ToolStarted, ToolType, ToolUseBlob, ToolUseState,
    ToolUseStatus, blob_uri,
};

use crate::read_image::{MAX_SOURCE_BYTES, ReadImageOutput, ReadImageRequest};

/// Combined image calls and canceled allocation responses, including uploads.
pub(crate) const MAX_ACTIVE_READS: usize = 8;
const IMAGE_TOO_LARGE_MESSAGE: &str =
    "typed media result exceeds the complete terminal frame byte limit";

/// Main-loop owner for verified transfers and one bounded decoder worker.
pub(crate) struct BlobImageManager {
    /// Typed Blob RPC writer.
    client: BlobClient,
    /// Outbound terminal-report handle.
    handle: ClientHandle,
    /// Immutable current session used by Blob request admission.
    session: Option<tau_proto::SessionId>,
    /// Active tool calls and their exact transfer state.
    calls: HashMap<ToolCallId, ActiveCall>,
    /// Outstanding Blob requests mapped back to their tool calls.
    requests: HashMap<BlobRequestId, ForegroundRequest>,
    /// Canceled Open/Begin requests retained until their allocations can be
    /// closed or aborted, under the same combined call bound.
    cleanup_allocations: HashMap<BlobRequestId, AllocationCleanup>,
    /// Verified jobs waiting for the single decoder.
    queued_decodes: VecDeque<DecodeJob>,
    /// Whether one decoder worker currently owns the process-wide decode
    /// permit.
    decode_active: bool,
    /// Worker completion queue drained only by the extension main loop.
    completions: Arc<Mutex<VecDeque<DecodeCompletion>>>,
    /// Manual runtime wake handle installed after startup.
    waker: Option<tau_client::ManualRuntimeWaker>,
    /// First terminal-report failure that must stop the extension loop.
    output_error: Option<tau_client::ClientError>,
}

/// Immutable reader selection shared by download and preparation.
enum ReadRequest {
    Image(ReadImageRequest),
    Audio(tau_proto::BlobKey),
}

impl ReadRequest {
    fn key(&self) -> &tau_proto::BlobKey {
        match self {
            Self::Image(request) => &request.key,
            Self::Audio(key) => key,
        }
    }

    fn prepare(self, bytes: &[u8]) -> Result<ReadImageOutput, MediaFailure> {
        match self {
            Self::Image(request) => request.prepare(bytes).map_err(MediaFailure::from),
            Self::Audio(key) => crate::read_audio::prepare(&key, bytes).map_err(|message| {
                MediaFailure::labeled(message, "unsupported audio format")
                    .identified("unsupported-audio-format")
            }),
        }
    }
}

/// A reader failure with a private diagnostic and optional safe status label.
struct MediaFailure {
    /// Detailed model-facing diagnostic.
    diagnostic: String,
    /// Static UI label, or empty to use the canonical error identifier.
    label: &'static str,
    /// Specific error identifier, when known without inspecting the diagnostic.
    identifier: Option<&'static str>,
}

impl MediaFailure {
    /// Pair a diagnostic with an independently chosen display label.
    fn labeled(diagnostic: impl Into<String>, label: &'static str) -> Self {
        Self {
            diagnostic: diagnostic.into(),
            label,
            identifier: None,
        }
    }

    /// Keep a known category separate from the detailed diagnostic.
    fn identified(mut self, identifier: &'static str) -> Self {
        self.identifier = Some(identifier);
        self
    }
}

impl From<String> for MediaFailure {
    fn from(diagnostic: String) -> Self {
        Self::labeled(diagnostic, "")
    }
}

/// One live tool call.
enum ActiveCall {
    /// Blob bytes are still transferring and being verified.
    Downloading {
        /// One contention budget across source and prepared media.
        retry: tau_client::RetryBackoff,
        /// Original routed invocation identity.
        invoke: ToolStarted,
        /// Parsed preparation request.
        request: ReadRequest,
        /// Verified-download state machine.
        download: Box<BlobDownload>,
    },
    /// Verified bytes are queued or executing in the decoder worker.
    Decoding {
        /// One contention budget across source and prepared media.
        retry: tau_client::RetryBackoff,
        /// Original routed invocation identity.
        invoke: ToolStarted,
        /// Cancellation observed directly by a running worker.
        cancelled: Arc<AtomicBool>,
    },
    /// Prepared bytes are uploading under the exact invocation's Blob
    /// policy.
    Uploading {
        /// One contention budget across source and prepared media.
        retry: tau_client::RetryBackoff,
        /// Original routed identity and captured image-storage policy.
        invoke: ToolStarted,
        /// One prepared payload and metadata awaiting verified publication.
        upload: Box<PreparedImageUpload>,
    },
}

/// Cleanup to issue when a canceled allocation's exact response arrives.
#[derive(Clone, Copy)]
enum AllocationKind {
    /// A pending Open may create a read requiring Close.
    Read,
    /// A pending Begin may create an upload requiring Abort.
    Upload,
}

/// Captured session and allocation type, never rebound to a later session.
struct AllocationCleanup {
    /// Session in the original allocation request.
    session: tau_proto::SessionId,
    /// Operation that determines which returned identity may be released.
    kind: AllocationKind,
}

/// Correlation retained for one foreground Blob request.
struct ForegroundRequest {
    /// Tool call that owns the foreground request.
    call_id: ToolCallId,
    /// Exact session used when the request was sent.
    session: tau_proto::SessionId,
}

/// One verified original awaiting off-loop decode.
struct DecodeJob {
    /// Original routed invocation identity.
    invoke: ToolStarted,
    /// Parsed preparation request.
    request: ReadRequest,
    /// Original blob metadata for the status link.
    source: ToolUseBlob,
    /// Complete verified original bytes.
    bytes: Vec<u8>,
    /// Cancellation shared with the main loop.
    cancelled: Arc<AtomicBool>,
}

/// One decoder worker completion.
struct DecodeCompletion {
    /// Owning call.
    call_id: ToolCallId,
    /// Exact decode incarnation, also carrying sticky cancellation authority.
    cancelled: Arc<AtomicBool>,
    /// Prepared result or bounded decoder error.
    result: Result<ReadImageOutput, MediaFailure>,
}

impl BlobImageManager {
    /// Creates a blob-backed image manager.
    pub(crate) fn new(handle: ClientHandle) -> Self {
        Self {
            client: BlobClient::new(handle.clone()),
            handle,
            session: None,
            calls: HashMap::new(),
            requests: HashMap::new(),
            cleanup_allocations: HashMap::new(),
            queued_decodes: VecDeque::new(),
            decode_active: false,
            completions: Arc::new(Mutex::new(VecDeque::new())),
            waker: None,
            output_error: None,
        }
    }

    /// Installs the runtime wake handle used by decoder completions.
    pub(crate) fn install_waker(&mut self, waker: tau_client::ManualRuntimeWaker) {
        self.waker = Some(waker);
    }

    /// Binds Blob requests to the current authenticated session.
    pub(crate) fn bind_session(&mut self, session: tau_proto::SessionId) {
        if self.session.as_ref() != Some(&session) {
            self.shutdown_session();
        }
        self.session = Some(session);
    }

    /// Starts one bounded foreground blob image read.
    pub(crate) fn start(&mut self, invoke: ToolStarted) {
        let request = ReadImageRequest::from_arguments(&invoke.arguments)
            .map(ReadRequest::Image)
            .map_err(MediaFailure::from);
        self.start_request(invoke, request);
    }

    /// Parse the key only, never a path or raster options.
    pub(crate) fn start_audio(&mut self, invoke: ToolStarted) {
        let request = parse_blob_key(&invoke.arguments)
            .map(ReadRequest::Audio)
            .map_err(|_| {
                MediaFailure::labeled(
                    "argument `key` must be a canonical blob reference or bare key",
                    "invalid blob reference",
                )
                .identified("invalid-blob-reference")
            });
        self.start_request(invoke, request);
    }

    fn start_request(&mut self, invoke: ToolStarted, request: Result<ReadRequest, MediaFailure>) {
        if self.calls.contains_key(&invoke.call_id) {
            // A duplicate start cannot replace captured policy or redirect an
            // outstanding transfer to another invocation.
            return;
        }
        if MAX_ACTIVE_READS <= self.calls.len() + self.cleanup_allocations.len() {
            self.report_error(
                &invoke,
                MediaFailure::labeled("too many active media reads", "media read limit reached")
                    .identified("media-read-busy"),
            );
            return;
        }
        let request = match request {
            Ok(request) => request,
            Err(message) => {
                self.report_error(&invoke, message);
                return;
            }
        };
        if let Err(error) = self.handle.report_tool_progress(ToolProgress {
            call_id: invoke.call_id.clone(),
            tool_name: invoke.tool_name.clone(),
            message: None,
            progress: None,
            display: Some(media_display(
                Some(request.key()),
                ToolUseStatus::InProgress,
                PROGRESS_INDICATOR_TEXT,
            )),
        }) {
            self.output_error.get_or_insert(error);
            return;
        }
        let call_id = invoke.call_id.clone();
        let download = Box::new(BlobDownload::with_max_bytes(
            request.key().clone(),
            tau_proto::BlobSize::new(tau_proto::BLOB_MAX_BYTES).expect("protocol max"),
        ));
        self.calls.insert(
            call_id.clone(),
            ActiveCall::Downloading {
                retry: Default::default(),
                invoke,
                request,
                download,
            },
        );
        self.start_next(&call_id);
    }

    /// Accepts one exact correlated Blob response.
    pub(crate) fn handle_result(&mut self, result: BlobResult) {
        let frame = HarnessOutputMessage::BlobResult(Box::new(result.clone()));
        if let Some(cleanup) = self.cleanup_allocations.remove(&result.request_id) {
            if tau_proto::blob_frame_fits(&frame) {
                let op = match (cleanup.kind, result.result) {
                    (AllocationKind::Read, Ok(tau_proto::BlobValue::Opened { read, .. })) => {
                        Some(tau_proto::BlobOp::Close { read })
                    }
                    (AllocationKind::Upload, Ok(tau_proto::BlobValue::Upload { upload })) => {
                        Some(tau_proto::BlobOp::Abort { upload })
                    }
                    _ => None,
                };
                if let Some(op) = op {
                    let _ = self.client.start_request(cleanup.session, op);
                }
            }
            return;
        }
        let Some(request) = self.requests.remove(&result.request_id) else {
            return;
        };
        let Some(mut call) = self.calls.remove(&request.call_id) else {
            return;
        };
        if !tau_proto::blob_frame_fits(&frame) {
            self.release(&call);
            self.finish_error(
                call,
                "blob response exceeded the complete frame limit".to_owned(),
            );
            return;
        }
        if matches!(result.result, Err(BlobError::Busy))
            && call.retry_mut().schedule(Instant::now())
        {
            self.calls.insert(request.call_id, call);
            return;
        }
        let value = match result.result {
            Ok(value) => value,
            Err(error) => {
                self.release(&call);
                self.finish_error(call, error);
                return;
            }
        };
        let accepted = match &mut call {
            ActiveCall::Downloading { download, .. } => download.accept(value),
            ActiveCall::Uploading { upload, .. } => upload.accept(value),
            ActiveCall::Decoding { .. } => Err(BlobError::Invalid),
        };
        if let Err(error) = accepted {
            self.release(&call);
            self.finish_error(call, error);
            return;
        }
        if let ActiveCall::Downloading { download, .. } = &call
            && download
                .descriptor()
                .is_some_and(|descriptor| (MAX_SOURCE_BYTES as u64) < descriptor.size.get())
        {
            self.release(&call);
            self.finish_error(
                call,
                MediaFailure::from(format!(
                    "media source exceeds the {} byte inspection limit",
                    MAX_SOURCE_BYTES
                ))
                .identified("media-source-limit-exceeded"),
            );
            return;
        }
        if call.is_complete() {
            match call {
                ActiveCall::Downloading {
                    retry,
                    invoke,
                    request,
                    download,
                } => {
                    let source = download.descriptor().expect("completed download").into();
                    match (*download).into_bytes() {
                        Ok(bytes) => self.queue_decode(invoke, request, source, bytes, retry),
                        Err(error) => self.report_error(&invoke, error),
                    }
                }
                ActiveCall::Uploading { invoke, upload, .. } => match (*upload).into_result() {
                    Ok(result) => self.report_prepared_result(result),
                    Err(error) => self.report_error(&invoke, error),
                },
                ActiveCall::Decoding { .. } => unreachable!("decoder has no Blob requests"),
            }
            return;
        }
        self.calls.insert(request.call_id.clone(), call);
        self.start_next(&request.call_id);
    }

    /// Cancels one active image call and reports one ordinary foreground
    /// cancellation.
    pub(crate) fn cancel(&mut self, cancelled: &ToolCancelled) {
        self.queued_decodes
            .retain(|job| job.invoke.call_id != cancelled.call_id);
        let Some(call) = self.calls.remove(&cancelled.call_id) else {
            return;
        };
        self.retire_requests(&call);
        if let ActiveCall::Decoding { cancelled, .. } = &call {
            cancelled.store(true, Ordering::Release);
        }
        self.release(&call);
        let invoke = call.invoke();
        let key = parse_blob_key(&invoke.arguments).ok();
        if let Err(error) = self.handle.report_tool_cancelled(ToolCancelled {
            output: None,
            captured_output: None,
            call_id: invoke.call_id.clone(),
            tool_name: invoke.tool_name.clone(),
            tool_type: ToolType::Function,
            presentation: Default::default(),
            display: Some(media_display(
                key.as_ref(),
                ToolUseStatus::Warning,
                "cancelled",
            )),
        }) {
            self.output_error.get_or_insert(error);
        }
    }

    /// Handles the actual harness cancellation request while retaining the
    /// original routed identity for the terminal report.
    pub(crate) fn cancel_request(&mut self, request: &tau_proto::ToolCancelRequest) {
        let Some(call) = self.calls.get(&request.target_call_id) else {
            return;
        };
        let invoke = call.invoke();
        let cancelled = ToolCancelled {
            output: None,
            captured_output: None,
            presentation: Default::default(),
            call_id: invoke.call_id.clone(),
            tool_name: invoke.tool_name.clone(),
            tool_type: ToolType::Function,
            display: None,
        };
        self.cancel(&cancelled);
    }

    /// Retires correlation while retaining late Open/Begin cleanup authority.
    fn retire_requests(&mut self, call: &ActiveCall) {
        let allocation = call.pending_allocation();
        let request_ids = self
            .requests
            .iter()
            .filter(|(_, request)| request.call_id == call.invoke().call_id)
            .map(|(request_id, _)| request_id.clone())
            .collect::<Vec<_>>();
        for request_id in request_ids {
            if let Some(request) = self.requests.remove(&request_id)
                && let Some(kind) = allocation
            {
                self.cleanup_allocations.insert(
                    request_id,
                    AllocationCleanup {
                        session: request.session,
                        kind,
                    },
                );
            }
        }
    }

    /// Earliest parked Blob operation across all media tools.
    pub(crate) fn retry_deadline(&self) -> Option<std::time::Instant> {
        self.calls
            .values()
            .filter_map(|call| match call {
                ActiveCall::Downloading { retry, .. } | ActiveCall::Uploading { retry, .. } => {
                    retry.deadline()
                }
                ActiveCall::Decoding { .. } => None,
            })
            .min()
    }

    fn retry_due(&mut self, now: std::time::Instant) {
        let due: Vec<_> = self
            .calls
            .iter_mut()
            .filter_map(|(id, call)| call.retry_mut().take_due(now).then(|| id.clone()))
            .collect();
        for id in due {
            self.start_next(&id);
        }
    }

    /// Drains worker completions and starts the next queued decode.
    pub(crate) fn drain(&mut self) {
        self.retry_due(Instant::now());
        loop {
            let completion = self
                .completions
                .lock()
                .expect("read_image completion queue poisoned")
                .pop_front();
            let Some(completion) = completion else {
                break;
            };
            self.decode_active = false;
            if !matches!(
                self.calls.get(&completion.call_id),
                Some(ActiveCall::Decoding { cancelled, .. })
                    if Arc::ptr_eq(cancelled, &completion.cancelled)
            ) {
                // A canceled worker may finish after this call id was reused.
                // It must not remove, upload for, or report another
                // incarnation.
                self.start_queued_decode();
                continue;
            }
            let Some(ActiveCall::Decoding {
                invoke,
                cancelled,
                retry,
            }) = self.calls.remove(&completion.call_id)
            else {
                self.start_queued_decode();
                continue;
            };
            if cancelled.load(Ordering::Acquire) {
                self.start_queued_decode();
                continue;
            }
            match completion.result {
                Ok(output) => self.finish_prepared(invoke, output, retry),
                Err(message) => self.report_error(&invoke, message),
            }
            self.start_queued_decode();
        }
    }

    /// Chooses transport only from the captured harness invocation policy.
    fn finish_prepared(
        &mut self,
        invoke: ToolStarted,
        output: ReadImageOutput,
        retry: tau_client::RetryBackoff,
    ) {
        let result = ToolResult {
            captured_output: None,
            presentation: Default::default(),
            call_id: invoke.call_id.clone(),
            tool_name: invoke.tool_name.clone(),
            tool_type: ToolType::Function,
            result: output.result,
            provider_content: output.provider_content,
            kind: ToolResultKind::Final,
            display: Some(output.display),
            originator: invoke.originator.clone(),
        };
        match invoke.invocation_policy.prepared_image_storage {
            tau_proto::PreparedImageStorage::Inline => self.report_prepared_result(result),
            tau_proto::PreparedImageStorage::Blob => match PreparedImageUpload::new(result) {
                Ok(upload) => {
                    let call_id = invoke.call_id.clone();
                    self.calls.insert(
                        call_id.clone(),
                        ActiveCall::Uploading {
                            retry,
                            invoke,
                            upload: Box::new(upload),
                        },
                    );
                    self.start_next(&call_id);
                }
                Err(error) => self.report_error(&invoke, error),
            },
        }
    }

    /// Takes the first mandatory terminal-report failure.
    pub(crate) fn take_output_error(&mut self) -> Option<tau_client::ClientError> {
        self.output_error.take()
    }

    /// Releases foreground work while retaining late allocation cleanup on a
    /// still-receiving transport. Already published uploads remain shared
    /// objects.
    pub(crate) fn shutdown_session(&mut self) {
        self.queued_decodes.clear();
        let calls = self.calls.drain().map(|(_, call)| call).collect::<Vec<_>>();
        for call in &calls {
            self.retire_requests(call);
            if let ActiveCall::Decoding { cancelled, .. } = call {
                cancelled.store(true, Ordering::Release);
            }
            self.release(call);
        }
        self.requests.clear();
        self.session = None;
    }

    /// Discards all ownership when the transport can no longer receive replies.
    pub(crate) fn shutdown_transport(&mut self) {
        self.shutdown_session();
        self.cleanup_allocations.clear();
    }

    fn start_next(&mut self, call_id: &ToolCallId) {
        let Some(call) = self.calls.get(call_id) else {
            return;
        };
        let Some(op) = call.next_op() else {
            return;
        };
        let result = self
            .session
            .clone()
            .ok_or(tau_client::ClientError::InvalidBlobRequest)
            .and_then(|session| {
                self.client
                    .start_request(session.clone(), op)
                    .map(|request_id| (request_id, session))
            });
        match result {
            Ok((request_id, session)) => {
                self.requests.insert(
                    request_id,
                    ForegroundRequest {
                        call_id: call_id.clone(),
                        session,
                    },
                );
            }
            Err(error) => {
                if let Some(call) = self.calls.remove(call_id) {
                    self.release(&call);
                    self.finish_error(call, format!("blob request failed: {error}"));
                }
            }
        }
    }

    fn queue_decode(
        &mut self,
        invoke: ToolStarted,
        request: ReadRequest,
        source: ToolUseBlob,
        bytes: Vec<u8>,
        retry: tau_client::RetryBackoff,
    ) {
        let cancelled = Arc::new(AtomicBool::new(false));
        self.calls.insert(
            invoke.call_id.clone(),
            ActiveCall::Decoding {
                retry,
                invoke: invoke.clone(),
                cancelled: Arc::clone(&cancelled),
            },
        );
        self.queued_decodes.push_back(DecodeJob {
            invoke,
            request,
            source,
            bytes,
            cancelled,
        });
        self.start_queued_decode();
    }

    fn start_queued_decode(&mut self) {
        if self.decode_active {
            return;
        }
        while let Some(job) = self.queued_decodes.pop_front() {
            if job.cancelled.load(Ordering::Acquire) {
                continue;
            }
            self.decode_active = true;
            let completions = Arc::clone(&self.completions);
            let waker = self.waker.clone();
            std::thread::spawn(move || {
                let call_id = job.invoke.call_id.clone();
                let result = job.request.prepare(&job.bytes).map(|mut output| {
                    if job.source.filename.is_some() {
                        output.display.args.clear();
                        output.display.blobs.push(job.source);
                    }
                    output
                });
                completions
                    .lock()
                    .expect("read_image completion queue poisoned")
                    .push_back(DecodeCompletion {
                        call_id,
                        cancelled: job.cancelled,
                        result,
                    });
                if let Some(waker) = waker {
                    waker.wake();
                }
            });
            break;
        }
    }

    fn release(&self, call: &ActiveCall) {
        let op = match call {
            ActiveCall::Downloading { download, .. } => download.close_op(),
            ActiveCall::Uploading { upload, .. } => upload.abort_op(),
            ActiveCall::Decoding { .. } => None,
        };
        let (Some(session), Some(op)) = (self.session.clone(), op) else {
            return;
        };
        let _ = self.client.start_request(session, op);
    }

    fn finish_error(&mut self, call: ActiveCall, failure: impl Into<MediaFailure>) {
        let invoke = call.invoke().clone();
        self.report_error(&invoke, failure);
    }

    fn report_error(&mut self, invoke: &ToolStarted, failure: impl Into<MediaFailure>) {
        let MediaFailure {
            diagnostic,
            label,
            identifier,
        } = failure.into();
        let key = parse_blob_key(&invoke.arguments).ok();
        let identifier = identifier.unwrap_or_else(|| {
            if invoke.tool_name.as_str().ends_with(crate::read_audio::NAME) {
                "audio-read-failed"
            } else {
                image_error_identifier(&diagnostic)
            }
        });
        if let Err(error) = self.handle.report_tool_error(ToolError {
            captured_output: None,
            presentation: Default::default(),
            call_id: invoke.call_id.clone(),
            tool_name: invoke.tool_name.clone(),
            tool_type: ToolType::Function,
            message: identifier.to_owned(),
            details: Some(
                tau_proto::ToolOutput::new()
                    .body(diagnostic)
                    .into_cbor()
                    .expect("valid image diagnostic"),
            ),
            display: Some(media_display(key.as_ref(), ToolUseStatus::Error, label)),
            originator: invoke.originator.clone(),
        }) {
            self.output_error.get_or_insert(error);
        }
    }

    fn report_prepared_result(&mut self, result: ToolResult) {
        match budget_prepared_result(result) {
            Ok(Ok(message)) => {
                if let Err(error) = self.handle.send(message) {
                    self.output_error.get_or_insert(error);
                }
            }
            Ok(Err(error)) => {
                if let Err(error) = self.handle.report_tool_error(error) {
                    self.output_error.get_or_insert(error);
                }
            }
            Err(error) => {
                self.output_error.get_or_insert(error);
            }
        }
    }
}

/// Parse the shared, strict key field without consulting any reader options.
pub(super) fn parse_blob_key(arguments: &CborValue) -> Result<BlobKey, String> {
    tau_proto::cbor_field(arguments, "key")
        .ok_or_else(|| "argument `key` must be a blob key".to_owned())?
        .deserialized::<BlobReference>()
        .map(BlobReference::into_key)
        .map_err(|_| "argument `key` must be a canonical blob reference or bare key".to_owned())
}

/// Display only the validated source locator, never the submitted key spelling.
///
/// See the [tool status line
/// guidelines](tau_proto::ToolUseState#tool-status-line-guidelines).
pub(super) fn media_display(
    key: Option<&BlobKey>,
    status: ToolUseStatus,
    label: &str,
) -> ToolUseState {
    ToolUseState {
        args: key.map(blob_uri).unwrap_or_default(),
        status,
        status_text: label.to_owned(),
        ..Default::default()
    }
}

fn budget_prepared_result(
    result: ToolResult,
) -> tau_client::ClientResult<Result<tau_proto::HarnessInputMessage, ToolError>> {
    let message =
        tau_proto::HarnessInputMessage::emit_with_persist(Event::ToolResultReported(result), false);
    if tau_client::encoded_outbound_frame_bytes(&message)? <= tau_client::MAX_OUTBOUND_FRAME_BYTES {
        return Ok(Ok(message));
    }
    let tau_proto::HarnessInputMessage::Emit(emit) = message else {
        unreachable!("constructed terminal emit")
    };
    let Event::ToolResultReported(result) = *emit.event else {
        unreachable!("constructed tool result")
    };
    let audio = result
        .provider_content
        .iter()
        .any(|part| part.media() == tau_proto::ToolMedia::Audio);
    let mut display = result.display;
    if let Some(display) = &mut display {
        display.status = ToolUseStatus::Error;
        display.status_text = IMAGE_TOO_LARGE_MESSAGE.to_owned();
    }
    Ok(Err(ToolError {
        captured_output: None,
        presentation: result.presentation,
        call_id: result.call_id,
        tool_name: result.tool_name,
        tool_type: result.tool_type,
        message: if audio {
            "audio-limit-exceeded"
        } else {
            "image-limit-exceeded"
        }
        .to_owned(),
        details: Some(
            tau_proto::ToolOutput::new()
                .body(IMAGE_TOO_LARGE_MESSAGE)
                .into_cbor()
                .expect("valid image limit diagnostic"),
        ),
        display,
        originator: result.originator,
    }))
}

impl ActiveCall {
    fn retry_mut(&mut self) -> &mut tau_client::RetryBackoff {
        match self {
            Self::Downloading { retry, .. }
            | Self::Decoding { retry, .. }
            | Self::Uploading { retry, .. } => retry,
        }
    }

    /// Returns the routed invocation identity shared by every state.
    fn invoke(&self) -> &ToolStarted {
        match self {
            Self::Downloading { invoke, .. }
            | Self::Decoding { invoke, .. }
            | Self::Uploading { invoke, .. } => invoke,
        }
    }

    /// Selects one sequential operation for the active transfer.
    fn next_op(&self) -> Option<tau_proto::BlobOp> {
        match self {
            Self::Downloading { download, .. } => download.next_op(),
            Self::Uploading { upload, .. } => upload.next_op(),
            Self::Decoding { .. } => None,
        }
    }

    /// Detects completion without retaining or allocating a speculative chunk.
    fn is_complete(&self) -> bool {
        match self {
            Self::Downloading { download, .. } => download.next_op().is_none(),
            Self::Uploading { upload, .. } => upload.is_complete(),
            Self::Decoding { .. } => false,
        }
    }

    /// Identifies operations whose late response can allocate unknown state.
    fn pending_allocation(&self) -> Option<AllocationKind> {
        match self {
            Self::Downloading { download, .. } if download.descriptor().is_none() => {
                Some(AllocationKind::Read)
            }
            Self::Uploading { upload, .. } if upload.awaiting_allocation() => {
                Some(AllocationKind::Upload)
            }
            _ => None,
        }
    }
}

/// Select a useful error category while retaining the original diagnostic body.
fn image_error_identifier(message: &str) -> &'static str {
    if message.starts_with("argument `region`") && message.contains("outside oriented source") {
        "image-region-out-of-bounds"
    } else if message.starts_with("argument `region`") || message.starts_with("argument `region.") {
        "invalid-image-region"
    } else if message.starts_with("argument `key`") {
        "invalid-blob-reference"
    } else if message.starts_with("argument ") || message.starts_with("missing string argument:") {
        "invalid-image-arguments"
    } else if message.starts_with("blob ") {
        "image-blob-transfer-failed"
    } else if message.contains("limit") {
        "image-limit-exceeded"
    } else {
        "image-decode-failed"
    }
}

impl From<BlobError> for MediaFailure {
    fn from(error: BlobError) -> Self {
        let label = match error {
            BlobError::Permission | BlobError::Unavailable => "blob storage is unavailable",
            BlobError::SessionMismatch => "blob session did not match",
            BlobError::NotFound => {
                return Self::labeled(
                    "blob was not found; import or upload the source again",
                    "blob not found",
                )
                .identified("media-blob-not-found");
            }
            BlobError::Integrity => "blob failed size or digest verification",
            BlobError::Invalid => "blob transfer returned an invalid response",
            BlobError::Io => "blob storage I/O failed",
            BlobError::Busy => {
                return Self::labeled("blob storage is busy", "blob storage is busy")
                    .identified("media-read-busy");
            }
        };
        Self::labeled(label, label)
    }
}
