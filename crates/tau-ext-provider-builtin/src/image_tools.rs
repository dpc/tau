//! Selected-account image production and main-loop-owned blob publication.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use tau_client::{BlobClient, BlobUpload, ClientHandle, ClientResult, ToolNameScope};
use tau_proto::{
    BlobKey, BlobOp, BlobRequestId, BlobResult, BlobValue, CborValue, ProviderName, SessionId,
    ToolCallId, ToolName, ToolStarted, ToolUseBlob, ToolUseBlobOutput, ToolUseStatus,
};
use tau_provider_codex::image_generation::{
    self, GenerationCancellation, GenerationError, InputImage,
};

use crate::{BuiltinProviderProfile, BuiltinProviderProfiles, ProviderRuntime, WorkerMessage};

pub(super) mod command;
mod inputs;
#[cfg(test)]
pub(crate) mod tests;
use inputs::Inputs;

/// Fixed bound shared by availability checks, network workers and uploads.
const MAX_CALLS: usize = 4;

/// Fixed production backend with a deterministic test seam, never
/// configuration.
type ImageExecutor = fn(
    tau_provider_codex::ResolvedCredentials,
    &str,
    &str,
    &tau_provider::OutboundNetworkPolicy,
    &GenerationCancellation,
    Vec<InputImage>,
) -> Result<Vec<u8>, GenerationError>;

/// Runtime authority and transfer correlations; no credential-bearing Debug.
pub(super) struct ImageTools {
    /// Startup-frozen wire name to selected provider namespace.
    declarations: HashMap<ToolName, Option<ProviderName>>,
    /// Current harness session announcement, not a model argument.
    pub(super) session: Option<SessionId>,
    /// One bounded call state until its ordinary terminal is reported.
    calls: HashMap<ToolCallId, ImageCall>,
    /// Exactly one outstanding blob operation per call.
    requests: HashMap<BlobRequestId, ToolCallId>,
    /// Open and Begin allocation cleanup survives cancellation; orphan slots
    /// bound churn.
    allocations: HashMap<BlobRequestId, Allocation>,
    /// Worker slots survive cancellation until their finite completion arrives.
    workers: HashSet<ToolCallId>,
    /// Backend function; tests replace it without live endpoint access.
    executor: ImageExecutor,
}

impl Default for ImageTools {
    fn default() -> Self {
        Self {
            declarations: HashMap::new(),
            session: None,
            calls: HashMap::new(),
            requests: HashMap::new(),
            allocations: HashMap::new(),
            workers: HashSet::new(),
            executor: image_generation::generate_with_images,
        }
    }
}

/// One accepted call, owning private bounded originals until worker dispatch.
pub(super) struct ImageCall {
    /// Ordinary tool identity and terminal reporting authority.
    started: ToolStarted,
    /// Captured session for directed Blob operations.
    session: SessionId,
    /// Selected declaration's account namespace.
    provider: Option<ProviderName>,
    /// Bounded instruction moved into the finite worker.
    prompt: String,
    /// Ordered blob occurrences, consumed after availability.
    attachments: Vec<BlobKey>,
    /// Display labels for verified originals in attachment order.
    input_labels: Vec<ToolUseBlob>,
    /// Shared latched worker cancellation.
    cancel: Arc<GenerationCancellation>,
    /// Shared across availability, attachment downloads and publication.
    retry: tau_client::RetryBackoff,
    /// One monotonic cutoff, independent of timer delivery order.
    deadline_at: Instant,
    /// Dropping a completed call wakes its deadline thread immediately.
    deadline: Option<mpsc::Sender<()>>,
    /// Current sequential transfer or paid-operation ownership.
    phase: Phase,
}

/// Paid effect can begin only after a correlated availability success.
enum Phase {
    Availability,
    Resolving(Inputs),
    Credentials {
        /// Secret read issue order for model publication.
        observation_seq: u64,
        request_id: String,
        originals: Vec<Vec<u8>>,
        profiles: Box<BuiltinProviderProfiles>,
        /// Most recent synchronous observation that read past this reply.
        superseded_by: Option<crate::CredentialObservation>,
    },
    Generating,
    Uploading(BlobUpload),
}

/// Keep only the original session and kind of allocation after retirement.
enum Allocation {
    Open(SessionId),
    Begin(SessionId),
}

impl Allocation {
    fn release(self, result: &BlobResult, handle: &ClientHandle) {
        let (session, op) = match (self, &result.result) {
            (Self::Open(session), Ok(BlobValue::Opened { read, .. }))
                if tau_proto::blob_identifier(read) =>
            {
                (session, BlobOp::Close { read: read.clone() })
            }
            (Self::Begin(session), Ok(BlobValue::Upload { upload }))
                if tau_proto::blob_identifier(upload) =>
            {
                (
                    session,
                    BlobOp::Abort {
                        upload: upload.clone(),
                    },
                )
            }
            _ => return,
        };
        let _ = BlobClient::new(handle.clone()).start_request(session, op);
    }
}

impl ImageCall {
    /// Projects current UI state, using verified labels once originals are
    /// resolved.
    fn display(&self, status: ToolUseStatus, label: &str) -> Option<tau_proto::ToolUseState> {
        let mut display = request_display(&self.started, status, label)?;
        if !self.input_labels.is_empty() {
            display.blobs.clone_from(&self.input_labels);
        }
        Some(display)
    }

    /// Reports a terminal error with the same input labels the running row
    /// used.
    fn report_error(&self, message: &str, handle: &ClientHandle) -> ClientResult<()> {
        report_error_with_display(
            &self.started,
            message,
            self.display(ToolUseStatus::Error, message),
            handle,
        )
    }

    fn expired(&self) -> bool {
        Instant::now() >= self.deadline_at
    }

    fn time_out(self, handle: &ClientHandle) -> ClientResult<()> {
        self.cancel.cancel();
        abort_transfers(&self, handle);
        self.report_error(
            "image generation or blob publication timed out; generation will not be retried",
            handle,
        )
    }
}

/// Pure declaration projection also used by credential-free inspection.
pub(super) fn declarations(
    profiles: &BuiltinProviderProfiles,
) -> Vec<tau_proto::ToolRegistrationDeclared> {
    profiles.providers.iter().enumerate().filter_map(|(index, (provider, profile))| {
        if !matches!(profile, BuiltinProviderProfile::Chatgpt(profile) if profile.image_generation) {
            return None;
        }
        Some(declaration(ToolName::new(format!("codex_image_{index}")), Some(provider.clone()), "Generate one original PNG using the selected ChatGPT account, or edit with optional ordered attachments (up to 5 blob keys for static PNG, JPEG or WebP originals). Omitted or empty attachments generate a new image. Attached original bytes, including metadata, are disclosed to that account; references can expire. Returns a bare blob key, size and MIME headers; pass directly to import or view_image. Originals persist independently of this session, including ephemeral sessions. No masks or batches."))
    }).collect()
}

/// Declares one implementation of the shared model-visible contract.
fn declaration(
    name: ToolName,
    provider_scope: Option<ProviderName>,
    description: &str,
) -> tau_proto::ToolRegistrationDeclared {
    tau_proto::ToolRegistrationDeclared {
        tool: tau_proto::ToolSpec {
            exec_signature: Some("(*, prompt: str, attachments: list[str] = ...) -> {blob: str, size: int, mime_type: str}".into()),
            cancellable: true,
            name,
            provider_scope,
            model_visible_name: Some(ToolName::new("generate_image")),
            description: Some(description.to_owned()),
            tool_type: tau_proto::ToolType::Function,
            parameters: Some(serde_json::json!({
                "type": "object",
                "properties": {
                    "prompt": {"type": "string", "minLength": 1, "maxLength": image_generation::MAX_PROMPT_BYTES},
                    "attachments": {"type": "array", "maxItems": image_generation::MAX_ATTACHMENTS,
                        "items": {"type": "string", "pattern": tau_proto::BLOB_ARGUMENT_PATTERN},
                        "description": "Ordered 24-lowercase-hex-digit blob keys; also accepts tau-blob:KEY or <tau-blob:KEY>. Image 1, image 2, etc. No paths, URLs, previews, file IDs or automatic history selection."}
                },
                "required": ["prompt"],
                "additionalProperties": false
            })),
            format: None,
            tags: Vec::new(),
            enabled_by_default: false,
            background_support: None,
            examples: Vec::new(),
        },
        tool_group: None,
        prompt_fragment: None,
    }
}

impl ImageTools {
    /// Synchronous hydration may read past queued replies on the same
    /// transport.
    /// Pin that exact observation here: a queued prompt can republish an
    /// older generation in the model declaration before our reply arrives.
    pub(super) fn supersede_credentials(
        &mut self,
        selected: Option<&ProviderName>,
        observations: &std::collections::BTreeMap<ProviderName, crate::CredentialObservation>,
    ) {
        for call in self.calls.values_mut() {
            if let Some(provider) = &call.provider
                && selected.is_none_or(|name| provider == name)
                && let Phase::Credentials { superseded_by, .. } = &mut call.phase
            {
                *superseded_by = Some(
                    observations
                        .get(provider)
                        .cloned()
                        .unwrap_or(crate::CredentialObservation::Unavailable),
                );
            }
        }
    }

    /// Match an asynchronous read against at most four live calls.
    pub(super) fn take_credentials(&mut self, request: &str) -> Option<ImageCall> {
        let id = self.calls.iter().find_map(|(id, call)| {
            matches!(&call.phase, Phase::Credentials { request_id, .. } if request_id == request)
                .then(|| id.clone())
        })?;
        self.calls.remove(&id)
    }

    pub(super) fn timeout(&mut self, id: &ToolCallId, handle: &ClientHandle) -> ClientResult<()> {
        let Some(call) = self.calls.remove(id) else {
            return Ok(());
        };
        self.requests.retain(|_, owner| owner != id);
        call.time_out(handle)
    }
    pub(super) fn configure(
        &mut self,
        profiles: &BuiltinProviderProfiles,
        configure: &tau_proto::Configure,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        let scope = ToolNameScope::from_configure(configure);
        for registration in declarations(profiles) {
            let wire = scope.wire_tool_name(&registration.tool.name)?;
            let provider = registration
                .tool
                .provider_scope
                .clone()
                .expect("scoped declaration");
            handle.register_local_tool(registration)?;
            self.declarations.insert(wire, Some(provider));
        }
        Ok(())
    }

    pub(super) fn start(
        &mut self,
        started: ToolStarted,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        let Some(provider) = self.declarations.get(&started.tool_name).cloned() else {
            return Ok(());
        };
        if self.calls.contains_key(&started.call_id) || self.workers.contains(&started.call_id) {
            return Ok(());
        }
        let Some((prompt, attachments)) = parse_arguments(&started.arguments) else {
            return report_error(
                &started,
                "expected a nonempty prompt up to 32 KiB and optional attachments of at most 5 blob references",
                handle,
            );
        };
        let Some(session) = self.session.clone() else {
            return report_error(&started, "image blob session is unavailable", handle);
        };
        if self.calls.len()
            + self
                .allocations
                .keys()
                .filter(|id| !self.requests.contains_key(*id))
                .count()
            + self
                .workers
                .iter()
                .filter(|id| !self.calls.contains_key(*id))
                .count()
            >= MAX_CALLS
        {
            return report_error(&started, "image generation capacity is busy", handle);
        }
        let deadline_at = Instant::now() + Duration::from_secs(420);
        handle.report_tool_progress(tau_proto::ToolProgress {
            call_id: started.call_id.clone(),
            tool_name: started.tool_name.clone(),
            message: None,
            progress: None,
            display: request_display(&started, tau_proto::ToolUseStatus::InProgress, "pending"),
        })?;
        let request =
            BlobClient::new(handle.clone()).start_request(session.clone(), BlobOp::Available)?;
        self.requests.insert(request, started.call_id.clone());
        self.calls.insert(
            started.call_id.clone(),
            ImageCall {
                started,
                session,
                provider,
                prompt,
                attachments,
                input_labels: Vec::new(),
                cancel: Arc::new(GenerationCancellation::default()),
                retry: Default::default(),
                deadline_at,
                deadline: None,
                phase: Phase::Availability,
            },
        );
        Ok(())
    }

    pub(super) fn generated(
        &mut self,
        call_id: ToolCallId,
        result: Result<Vec<u8>, GenerationError>,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        self.generated_result(call_id, result.map_err(|error| error.to_string()), handle)
    }

    fn generated_result(
        &mut self,
        call_id: ToolCallId,
        result: Result<Vec<u8>, String>,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        self.workers.remove(&call_id);
        if !self
            .calls
            .get(&call_id)
            .is_some_and(|call| matches!(call.phase, Phase::Generating))
        {
            return Ok(());
        }
        let mut call = self
            .calls
            .remove(&call_id)
            .expect("checked generating call");
        if call.expired() {
            return call.time_out(handle);
        }
        let bytes = match result {
            Ok(bytes) => bytes,
            Err(error) => return call.report_error(&error, handle),
        };
        let Ok(upload) = BlobUpload::with_metadata(bytes, None, Some("image/png".into())) else {
            return call.report_error("generated image exceeds blob limits", handle);
        };
        call.phase = Phase::Uploading(upload);
        self.submit_upload(call, handle)
    }

    fn submit_upload(&mut self, call: ImageCall, handle: &ClientHandle) -> ClientResult<()> {
        if call.expired() {
            return call.time_out(handle);
        }
        let Phase::Uploading(upload) = &call.phase else {
            unreachable!("upload phase");
        };
        if let Some(descriptor) = upload.descriptor() {
            let mut display = call.display(ToolUseStatus::Success, "ok");
            if let Some(display) = &mut display {
                display.blob_output = Some(ToolUseBlobOutput::Ready(descriptor.into()));
            }
            return handle.report_tool_result(tau_proto::ToolResult {
                captured_output: None,
                call_id: call.started.call_id,
                tool_name: call.started.tool_name,
                tool_type: tau_proto::ToolType::Function,
                result: CborValue::Map(vec![
                    (
                        CborValue::Text("blob".into()),
                        CborValue::Text(descriptor.key.to_string()),
                    ),
                    (
                        CborValue::Text("size".into()),
                        CborValue::Integer(descriptor.size.get().into()),
                    ),
                    (
                        CborValue::Text("mime_type".into()),
                        CborValue::Text("image/png".into()),
                    ),
                ]),
                presentation: Default::default(),
                provider_content: Vec::new(),
                kind: Default::default(),
                display,
                originator: call.started.originator,
            });
        }
        let op = upload.next_op().expect("unfinished upload");
        self.submit_transfer(call, op, handle)
    }

    /// Earliest parked request across all live image calls.
    pub(super) fn retry_deadline(&self) -> Option<Instant> {
        self.calls
            .values()
            .filter_map(|call| call.retry.deadline())
            .min()
    }

    /// Reissue only the rejected Blob operation, never the generator.
    pub(super) fn retry_due(&mut self, now: Instant, handle: &ClientHandle) -> ClientResult<()> {
        let due: Vec<_> = self
            .calls
            .iter_mut()
            .filter_map(|(id, call)| call.retry.take_due(now).then(|| id.clone()))
            .collect();
        for id in due {
            let call = self.calls.remove(&id).expect("parked call");
            if call.expired() {
                call.time_out(handle)?;
                continue;
            }
            let op = match &call.phase {
                Phase::Availability => BlobOp::Available,
                Phase::Resolving(inputs) => inputs.next_op().expect("unfinished download"),
                Phase::Uploading(upload) => upload.next_op().expect("unfinished upload"),
                _ => unreachable!("only Blob operations can be parked"),
            };
            self.submit_transfer(call, op, handle)?;
        }
        Ok(())
    }

    fn submit_transfer(
        &mut self,
        call: ImageCall,
        op: BlobOp,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        let allocation = match op {
            BlobOp::Open { .. } => Some(Allocation::Open(call.session.clone())),
            BlobOp::Begin { .. } => Some(Allocation::Begin(call.session.clone())),
            _ => None,
        };
        let request = match BlobClient::new(handle.clone()).start_request(call.session.clone(), op)
        {
            Ok(request) => request,
            Err(error) => {
                abort_transfers(&call, handle);
                return Err(error);
            }
        };
        if let Some(allocation) = allocation {
            self.allocations.insert(request.clone(), allocation);
        }
        self.requests.insert(request, call.started.call_id.clone());
        self.calls.insert(call.started.call_id.clone(), call);
        Ok(())
    }

    pub(super) fn cancel(&mut self, id: &ToolCallId, handle: &ClientHandle) -> ClientResult<()> {
        let Some(call) = self.calls.remove(id) else {
            return Ok(());
        };
        self.requests.retain(|_, owner| owner != id);
        call.cancel.cancel();
        abort_transfers(&call, handle);
        let display = call.display(ToolUseStatus::Warning, "cancelled");
        handle.report_tool_cancelled(tau_proto::ToolCancelled {
            output: None,
            captured_output: None,
            call_id: call.started.call_id,
            tool_name: call.started.tool_name,
            tool_type: tau_proto::ToolType::Function,
            presentation: Default::default(),
            display,
        })
    }

    pub(super) fn cancel_all(&mut self, handle: &ClientHandle) -> ClientResult<()> {
        for id in self.calls.keys().cloned().collect::<Vec<_>>() {
            self.cancel(&id, handle)?;
        }
        Ok(())
    }

    pub(super) fn abandon_all(&mut self) {
        for call in self.calls.values() {
            call.cancel.cancel();
        }
        self.calls.clear();
        self.requests.clear();
        self.allocations.clear();
        // In-flight workers retain capacity until completion, even on restart.
    }
}

/// Image transfers run identically for a provider or a configured Tool peer.
/// Only dispatch and the worker wake-up target are backend-specific.
pub(super) trait ImageRuntime {
    fn tools(&mut self) -> &mut ImageTools;
    fn timeout_notifier(&self, id: ToolCallId) -> Option<Box<dyn FnOnce() + Send>>;
    fn start_available_image(
        &mut self,
        call: ImageCall,
        originals: Vec<Vec<u8>>,
        handle: &ClientHandle,
    ) -> ClientResult<()>;
    /// A deadline wakes the ordinary loop without borrowing or polling its
    /// input.
    fn start_image_call(
        &mut self,
        started: ToolStarted,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        let id = started.call_id.clone();
        if self.tools().calls.contains_key(&id) {
            return Ok(());
        }
        self.tools().start(started, handle)?;
        let notify = self.timeout_notifier(id.clone());
        if let Some(call) = self.tools().calls.get_mut(&id)
            && let Some(notify) = notify
        {
            let (finished, completion) = mpsc::channel();
            call.deadline = Some(finished);
            let deadline = call.deadline_at;
            let cancel = call.cancel.clone();
            std::thread::spawn(move || {
                if completion.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    != Err(mpsc::RecvTimeoutError::Timeout)
                {
                    return;
                }
                cancel.cancel();
                notify();
            });
        }
        Ok(())
    }
    fn handle_image_blob_result(
        &mut self,
        result: BlobResult,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        let allocation = self.tools().allocations.remove(&result.request_id);
        let Some(mut call) = self
            .tools()
            .requests
            .remove(&result.request_id)
            .and_then(|id| self.tools().calls.remove(&id))
        else {
            if let Some(allocation) = allocation {
                allocation.release(&result, handle);
            }
            return Ok(());
        };
        let frame = tau_proto::HarnessOutputMessage::BlobResult(Box::new(result.clone()));
        if !tau_proto::blob_frame_fits(&frame) || call.expired() {
            if let Some(allocation) = allocation {
                allocation.release(&result, handle);
            }
            if call.expired() {
                return call.time_out(handle);
            }
            abort_transfers(&call, handle);
            return call.report_error("image blob response exceeded limits", handle);
        }
        if matches!(result.result, Err(tau_proto::BlobError::Busy))
            && call.retry.schedule(Instant::now())
        {
            self.tools()
                .calls
                .insert(call.started.call_id.clone(), call);
            return Ok(());
        }
        // An Open may allocate even if its descriptor fails validation.
        let opened_read = match &result.result {
            Ok(BlobValue::Opened { read, .. })
                if matches!(allocation, Some(Allocation::Open(_))) =>
            {
                Some(read.clone())
            }
            _ => None,
        };
        let Ok(value) = result.result else {
            abort_transfers(&call, handle);
            return call.report_error(
                "image blob storage is unavailable; generation will not be retried",
                handle,
            );
        };
        match &mut call.phase {
            Phase::Availability if value == BlobValue::Done => {
                if call.attachments.is_empty() {
                    self.start_available_image(call, Vec::new(), handle)
                } else {
                    call.phase =
                        Phase::Resolving(Inputs::new(std::mem::take(&mut call.attachments)));
                    self.submit_image_input(call, handle)
                }
            }
            Phase::Resolving(inputs) => {
                if inputs.accept(value).is_err() {
                    if let Some(read) = opened_read {
                        close_read(&call.session, BlobOp::Close { read }, handle);
                    } else {
                        abort_transfers(&call, handle);
                    }
                    return call.report_error(
                        "image attachment transfer failed; no image request sent",
                        handle,
                    );
                }
                self.submit_image_input(call, handle)
            }
            Phase::Uploading(upload) => {
                if upload.accept(value).is_err() {
                    abort_transfers(&call, handle);
                    return call.report_error(
                        "image blob publication failed; generation will not be retried",
                        handle,
                    );
                }
                self.tools().submit_upload(call, handle)
            }
            _ => call.report_error("unexpected image blob response", handle),
        }
    }

    /// Keeps exactly one original transfer operation outstanding per call.
    fn submit_image_input(
        &mut self,
        mut call: ImageCall,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        if call.expired() {
            return call.time_out(handle);
        }
        let Phase::Resolving(inputs) = &call.phase else {
            unreachable!("input phase")
        };
        if let Some(op) = inputs.next_op() {
            self.tools().submit_transfer(call, op, handle)
        } else {
            let Phase::Resolving(inputs) = std::mem::replace(&mut call.phase, Phase::Availability)
            else {
                unreachable!("input phase")
            };
            match inputs.into_originals() {
                Ok(inputs) => {
                    call.input_labels = inputs.labels;
                    if call
                        .input_labels
                        .iter()
                        .any(|label| label.filename.is_some())
                    {
                        handle.report_tool_progress(tau_proto::ToolProgress {
                            call_id: call.started.call_id.clone(),
                            tool_name: call.started.tool_name.clone(),
                            message: None,
                            progress: None,
                            display: call.display(ToolUseStatus::InProgress, "pending"),
                        })?;
                    }
                    self.start_available_image(call, inputs.originals, handle)
                }
                Err(_) => call.report_error(
                    "image attachment verification failed; no image request sent",
                    handle,
                ),
            }
        }
    }
}

impl<F> ImageRuntime for ProviderRuntime<F>
where
    F: FnMut(Option<&ProviderName>) -> BuiltinProviderProfiles + 'static,
{
    fn tools(&mut self) -> &mut ImageTools {
        &mut self.images.tools
    }
    fn timeout_notifier(&self, id: ToolCallId) -> Option<Box<dyn FnOnce() + Send>> {
        let waker = self.worker_waker.clone()?;
        let tx = self.worker_tx.clone();
        Some(Box::new(move || {
            let _ = crate::send_worker_message(
                &tx,
                &waker,
                WorkerMessage::ImageTimedOut { call_id: id },
            );
        }))
    }
    /// Resolves selected credentials only after storage admitted this call.
    fn start_available_image(
        &mut self,
        mut call: ImageCall,
        originals: Vec<Vec<u8>>,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        let provider = call.provider.as_ref().expect("scoped provider declaration");
        self.supersede_quota_reads(Some(provider));
        let profiles = crate::load_fresh_provider_profiles(
            &mut self.load_prompt_profiles,
            &self.configuration.codemode,
            provider,
        );
        if let (Some(crate::ProviderCredential::Stored(reference)), Some(client)) = (
            profiles.credentials.get(provider),
            &self.extension_data_client,
        ) {
            let observation_seq = self.declared.issue_read();
            let request_id = client.start_request(
                tau_proto::ExtensionDataScope::Secret,
                tau_proto::ExtensionDataRequestOp::ReadFile {
                    path: reference.path().clone(),
                },
            )?;
            call.phase = Phase::Credentials {
                observation_seq,
                request_id,
                originals,
                profiles: Box::new(profiles),
                superseded_by: None,
            };
            self.images
                .tools
                .calls
                .insert(call.started.call_id.clone(), call);
            return Ok(());
        }
        self.dispatch_image(call, originals, &profiles, handle)
    }
}

impl<F> ProviderRuntime<F>
where
    F: FnMut(Option<&ProviderName>) -> BuiltinProviderProfiles + 'static,
{
    /// Only a live, correlated call can observe this generation or start work.
    pub(super) fn finish_image_credentials(
        &mut self,
        mut call: ImageCall,
        result: tau_proto::ExtensionDataResult,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        if call.expired() {
            return call.time_out(handle);
        }
        let Phase::Credentials {
            observation_seq,
            mut profiles,
            originals,
            superseded_by,
            ..
        } = std::mem::replace(&mut call.phase, Phase::Availability)
        else {
            unreachable!("matched Secret request")
        };
        let provider = call.provider.as_ref().expect("selected account");
        let observations = crate::hydrate_selected_reply(&mut profiles, result.result);
        if let Some(current) = superseded_by {
            if !matches!(current, crate::CredentialObservation::Contents(_))
                || observations.get(provider) != Some(&current)
            {
                return call.report_error(
                    "selected image account changed during credential lookup",
                    handle,
                );
            }
        } else {
            self.configuration.exports.observe_async(
                provider,
                &result.request_id,
                &profiles,
                &observations,
            );
            self.publish_selected_models_if_changed(
                observation_seq,
                provider,
                &profiles,
                observations,
                handle,
            )?;
        }
        self.dispatch_image(call, originals, &profiles, handle)
    }

    fn dispatch_image(
        &mut self,
        mut call: ImageCall,
        originals: Vec<Vec<u8>>,
        profiles: &BuiltinProviderProfiles,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        if call.expired() {
            return call.time_out(handle);
        }
        let deadline = call.deadline_at;
        let provider = call.provider.as_ref().expect("selected account");
        let Some(BuiltinProviderProfile::Chatgpt(profile)) = profiles.providers.get(provider)
        else {
            return call.report_error("selected image account is unavailable", handle);
        };
        if profile.auth.access_token.is_empty()
            || (profile.auth.expires_at_ms != 0 && profile.auth.expires_at_ms <= crate::now_ms())
        {
            return call.report_error("selected image account requires authentication", handle);
        }
        let credentials = tau_provider_codex::ResolvedCredentials::new(
            profile.auth.access_token.clone(),
            profile.auth.account_id.clone(),
        );
        let Some(waker) = self.worker_waker.clone() else {
            return call.report_error("image worker is unavailable", handle);
        };
        let tx = self.worker_tx.clone();
        let network = self.codex_runtime.network_arc();
        let cancel = Arc::clone(&call.cancel);
        let prompt = std::mem::take(&mut call.prompt);
        let executor = self.images.tools.executor;
        let id = call.started.call_id.clone();
        call.phase = Phase::Generating;
        self.images.tools.calls.insert(id.clone(), call);
        self.images.tools.workers.insert(id.clone());
        std::thread::spawn(move || {
            let result = (|| {
                let mut images = Vec::with_capacity(originals.len());
                for original in originals {
                    if cancel.is_cancelled() || Instant::now() >= deadline {
                        return Err(GenerationError::Cancelled);
                    }
                    images.push(InputImage::validate(original)?);
                }
                if cancel.is_cancelled() || Instant::now() >= deadline {
                    return Err(GenerationError::Cancelled);
                }
                executor(credentials, &prompt, id.as_str(), &network, &cancel, images)
            })();
            let _ = crate::send_worker_message(
                &tx,
                &waker,
                WorkerMessage::ImageGenerated {
                    call_id: id,
                    result,
                },
            );
        });
        Ok(())
    }
}

fn parse_arguments(arguments: &CborValue) -> Option<(String, Vec<BlobKey>)> {
    let CborValue::Map(entries) = arguments else {
        return None;
    };
    let mut prompt = None;
    let mut attachments = None;
    for (key, value) in entries {
        match (key, value) {
            (CborValue::Text(key), CborValue::Text(value))
                if key == "prompt"
                    && prompt.is_none()
                    && !value.trim().is_empty()
                    && value.len() <= image_generation::MAX_PROMPT_BYTES =>
            {
                prompt = Some(value.clone())
            }
            (CborValue::Text(key), CborValue::Array(values))
                if key == "attachments"
                    && attachments.is_none()
                    && values.len() <= image_generation::MAX_ATTACHMENTS =>
            {
                attachments = Some(
                    values
                        .iter()
                        .map(|value| {
                            value
                                .deserialized::<tau_proto::BlobReference>()
                                .ok()
                                .map(tau_proto::BlobReference::into_key)
                        })
                        .collect::<Option<Vec<_>>>()?,
                );
            }
            _ => return None,
        }
    }
    Some((prompt?, attachments.unwrap_or_default()))
}

/// Projects only validated public request fields, never image bytes or worker
/// state. Read the original arguments because resolution consumes attachments.
fn request_display(
    started: &ToolStarted,
    status: tau_proto::ToolUseStatus,
    status_text: &str,
) -> Option<tau_proto::ToolUseState> {
    let (prompt, attachments) = parse_arguments(&started.arguments)?;
    let count = attachments.len();
    let mut text = format!("Prompt:\n{prompt}");
    if !attachments.is_empty() {
        text.push_str("\n\nAttachments:");
        for (index, key) in attachments.iter().enumerate() {
            let _ = write!(&mut text, "\n{}. {}", index + 1, tau_proto::blob_uri(key));
        }
    }
    Some(tau_proto::ToolUseState {
        blobs: attachments.into_iter().map(ToolUseBlob::from).collect(),
        blob_output: (status == ToolUseStatus::InProgress).then_some(ToolUseBlobOutput::Pending),
        stats: tau_proto::ToolUseStats {
            bytes: Some(prompt.len() as u64),
            ..Default::default()
        },
        progress_counters: if count == 0 {
            Vec::new()
        } else {
            vec![tau_proto::ProgressCounter {
                label: Some("att".into()),
                unit: tau_proto::ProgressUnit::Count,
                complete: Some(count as u64),
                total: None,
            }]
        },
        status,
        status_text: status_text.to_owned(),
        payload: Some(tau_proto::ToolUsePayload::Text { text }),
        ..Default::default()
    })
}

/// Releases any owned input read or output upload without retrying paid work.
fn abort_transfers(call: &ImageCall, handle: &ClientHandle) {
    if let Phase::Resolving(inputs) = &call.phase
        && let Some(op) = inputs.close_op()
    {
        close_read(&call.session, op, handle);
    }
    if let Phase::Uploading(upload) = &call.phase
        && let Some(op) = upload.abort_op()
    {
        let _ = BlobClient::new(handle.clone()).start_request(call.session.clone(), op);
    }
}

/// Best-effort cleanup does not retry paid work or retain more correlations.
fn close_read(session: &SessionId, op: BlobOp, handle: &ClientHandle) {
    if let BlobOp::Close { read } = &op
        && tau_proto::blob_identifier(read)
    {
        let _ = BlobClient::new(handle.clone()).start_request(session.clone(), op);
    }
}
fn report_error(started: &ToolStarted, message: &str, handle: &ClientHandle) -> ClientResult<()> {
    report_error_with_display(
        started,
        message,
        request_display(started, ToolUseStatus::Error, message),
        handle,
    )
}

fn report_error_with_display(
    started: &ToolStarted,
    message: &str,
    display: Option<tau_proto::ToolUseState>,
    handle: &ClientHandle,
) -> ClientResult<()> {
    handle.report_tool_error(tau_proto::ToolError {
        captured_output: None,
        call_id: started.call_id.clone(),
        tool_name: started.tool_name.clone(),
        tool_type: tau_proto::ToolType::Function,
        message: "image-generation-failed".to_owned(),
        details: Some(
            tau_proto::ToolOutput::new()
                .body(message)
                .into_cbor()
                .expect("valid image generation diagnostic"),
        ),
        presentation: Default::default(),
        display,
        originator: started.originator.clone(),
    })
}
