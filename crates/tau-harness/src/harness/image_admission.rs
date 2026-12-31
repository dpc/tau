//! Tool-result image admission remains pending runtime work until verified
//! bytes and durable roots permit the ordinary canonical terminal path.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::*;
use crate::image_verification::{
    ImageVerificationCompleted, ImageVerificationOwner, ImageVerificationRequest,
    ImageVerificationTerminal,
};

/// Logical ownership is separate from the worker's queued/physical/completion
/// permit.
#[derive(Default)]
pub(crate) struct ImageAdmissionRuntime {
    /// At most one verification or settling terminal per existing tool call.
    pending: HashMap<ToolCallId, PendingImageAdmission>,
}

/// Captured authority survives I/O but never becomes a semantic reservation.
struct PendingImageAdmission {
    /// Exact original call/source/runtime/lease ownership.
    owner: ImageVerificationOwner,
    /// Per-operation identity, revoked independently of connection lifetime.
    live: Arc<AtomicBool>,
    /// A competing error/cancellation already owns terminal settlement.
    settling: bool,
}

impl ImageAdmissionRuntime {
    /// Prevents duplicate producer reports from creating more verification
    /// work.
    pub(super) fn contains(&self, call_id: &str) -> bool {
        self.pending.contains_key(call_id)
    }

    /// Identifies a terminal already submitted by verification cancellation.
    pub(super) fn is_settling(&self, call_id: &str) -> bool {
        self.pending
            .get(call_id)
            .is_some_and(|pending| pending.settling)
    }

    /// Revokes work without publishing or changing ordinary call settlement.
    pub(super) fn cancel(&mut self, call_id: &str) -> Option<ImageVerificationOwner> {
        let pending = self.pending.get_mut(call_id)?;
        pending.live.store(false, Ordering::Release);
        if pending.settling {
            return None;
        }
        pending.settling = true;
        Some(pending.owner.clone())
    }

    /// Retires exact call authority only when its normal runtime tracking ends.
    pub(super) fn remove(&mut self, call_id: &str) {
        if let Some(pending) = self.pending.remove(call_id) {
            pending.live.store(false, Ordering::Release);
        }
    }

    /// Disconnect revokes storage work before lifecycle synthesis can run.
    pub(super) fn disconnect(&mut self, connection: &tau_proto::ConnectionId) {
        for pending in self.pending.values_mut() {
            if &pending.owner.connection == connection {
                pending.live.store(false, Ordering::Release);
            }
        }
    }

    /// Revokes every physical job before session teardown releases writer
    /// leases.
    pub(super) fn revoke_all(&mut self) {
        for pending in self.pending.values_mut() {
            pending.live.store(false, Ordering::Release);
        }
    }
}

impl Drop for ImageAdmissionRuntime {
    fn drop(&mut self) {
        for pending in self.pending.values() {
            pending.live.store(false, Ordering::Release);
        }
    }
}

impl Harness {
    /// The outer declaration is harness-owned. Its children have already
    /// passed directed media admission; only this terminal owns their images.
    pub(crate) fn finish_exec_images(
        &mut self,
        owner: &crate::internal_tools::AgentOwnedInternalToolCall,
        text: String,
        provider_content: Vec<tau_proto::ToolResultContentPart>,
    ) {
        let cid = owner.conversation_id();
        let call = owner.call();
        let result = ToolResult {
            captured_output: None,
            presentation: Default::default(),
            call_id: call.id.clone(),
            tool_name: owner.visible_tool_name().clone(),
            tool_type: call.tool_type,
            result: CborValue::Text(text),
            provider_content,
            kind: ToolResultKind::Final,
            display: None,
            originator: tau_proto::PromptOriginator::User,
        };
        if result
            .provider_content
            .iter()
            .any(|part| self.print_target(cid, &call.id, part.media()).is_err())
            || (!self
                .tool_routing
                .tool_runtime
                .tool_turn
                .background_selected(&call.id)
                && self.validate_owned_tool_result(cid, &result).is_err())
        {
            self.omit_exec_media(
                cid,
                call.id.clone(),
                result.tool_name,
                call.tool_type,
                result.result,
            );
            return;
        }
        self.publish_harness_owned_terminal_tool_result(Some(cid), None, result);
    }

    /// Drop only the media. The bounded exec text includes any advisory and
    /// footer, and may be the only evidence of already completed effects.
    pub(super) fn omit_exec_media(
        &mut self,
        cid: &AgentId,
        id: ToolCallId,
        name: ToolName,
        kind: ToolType,
        output: CborValue,
    ) {
        self.finish_harness_owned_tool_with_error(
            cid,
            id,
            name,
            kind,
            "exec media omitted: authorization or transcript validation failed".into(),
            output
                .as_text()
                .is_some_and(|text| !text.is_empty())
                .then_some(output),
        );
    }

    /// Only the private operation sets this capability on an exec child.
    pub(super) fn print_child_owner(&self, id: &ToolCallId) -> Option<&AgentId> {
        let runtime = &self.tool_routing.tool_runtime;
        runtime.exec_inner_calls.get(id)?;
        runtime.pending_tools.get(id)?.provider_media?;
        runtime.peer_internal_tool_agents.get(id)
    }

    pub(super) fn admit_print_child(
        &mut self,
        cid: &AgentId,
        source: &tau_proto::ConnectionId,
        result: ToolResult,
    ) {
        use tau_proto::PreparedImageStorage;
        let runtime = &self.tool_routing.tool_runtime;
        if runtime.claimed_peer_terminals.contains(&result.call_id)
            || runtime.images.contains(&result.call_id)
        {
            return;
        }
        let tool = &self.tool_routing.tool_runtime.pending_tools[&result.call_id];
        if result.kind == ToolResultKind::Final
            && self.runtime_io.codemode.owns_live_source(&result.call_id)
            && let [part] = result.provider_content.as_slice()
            && Some(part.media()) == tool.provider_media
            && part.is_media_reference() == (tool.image_storage == PreparedImageStorage::Blob)
            && tau_core::validate_provider_media(part).is_ok()
        {
            if part.is_media_reference() {
                self.begin_tool_image_admission(cid, source, result);
            } else {
                self.finish_print_child(result, Ok(()));
            }
            return;
        }
        self.finish_print_child(result, Err("media preparation failed"));
    }

    fn finish_print_child(
        &mut self,
        mut result: ToolResult,
        verification: Result<(), &'static str>,
    ) {
        if self
            .tool_routing
            .tool_runtime
            .claimed_peer_terminals
            .contains(&result.call_id)
        {
            return;
        }
        // Use the request's original key, not the utility's result, display,
        // or prepared media reference. The terminal row has no media payload.
        let source_display = self
            .tool_routing
            .tool_runtime
            .exec_inner_calls
            .get(&result.call_id)
            .and_then(|child| child.media_source_key.as_ref())
            .map(|key| tau_proto::ToolUseState {
                args: tau_proto::blob_uri(key),
                ..Default::default()
            });
        if verification.is_ok()
            && let Some(part) = result.provider_content.pop()
            && self.runtime_io.codemode.stage_image(&result.call_id, part)
        {
            // Settle runtime accounting without forwarding utility metadata.
            result.result = CborValue::Null;
            result.captured_output = None;
            result.display = source_display.map(|mut display| {
                display.status_text = "ok".to_owned();
                display
            });
            result.presentation = Default::default();
            self.publish_terminal_tool_result(None, Some(harness_connection_id()), result);
        } else {
            let mut error = image_admission_error(
                &result,
                verification.err().unwrap_or("media preparation failed"),
            );
            error.display = source_display.map(|mut display| {
                display.status = tau_proto::ToolUseStatus::Error;
                display
            });
            self.publish_terminal_tool_error(None, Some(harness_connection_id()), error);
        }
    }

    /// Captures prepared-image storage before interception. Only a persistent
    /// session/agent with live scoped I/O authority may require durable refs.
    pub(super) fn prepared_image_storage_for_tool(
        &self,
        cid: &AgentId,
        target: &ToolRouteTarget,
        allows_provider_image: bool,
    ) -> tau_proto::PreparedImageStorage {
        if allows_provider_image
            && let ToolRouteTarget::Extension(source) = target
            && self.image_verification_owner(cid, source).is_some()
        {
            tau_proto::PreparedImageStorage::Blob
        } else {
            tau_proto::PreparedImageStorage::Inline
        }
    }

    /// Captures metadata-only authority before worker admission, without CAS
    /// I/O.
    pub(super) fn image_verification_owner(
        &self,
        cid: &AgentId,
        source: &tau_proto::ConnectionId,
    ) -> Option<ImageVerificationOwner> {
        if !self.session_runtime.storage_mode.is_durable()
            || self.session_runtime.shutdown_published
        {
            return None;
        }
        let agent = self.agent_runtime.agent_registry.agents.get(cid)?;
        if agent.identity.persistence.is_ephemeral()
            || agent.identity.session_id != self.session_runtime.current_session_id
        {
            return None;
        }
        let agent_id = agent.identity.agent_id.as_ref()?;
        let lease = self
            .session_runtime
            .agent_store
            .managed_persistence_lease(agent_id)?;
        lease.validate_agent_io_authority().ok()?;
        let entry = self.extensions.entries.get(source)?;
        if entry.state == ExtensionState::Disconnected
            || !matches!(
                entry.kind,
                ClientKind::Tool | ClientKind::Core | ClientKind::Provider
            )
        {
            return None;
        }
        Some(ImageVerificationOwner {
            cid: cid.clone(),
            runtime_incarnation: agent.identity.runtime_incarnation,
            session_id: self.session_runtime.current_session_id.clone(),
            session_generation: self.session_runtime.current_session_generation,
            connection: source.clone(),
            instance_id: entry.instance_id,
            lease,
        })
    }

    /// Revalidates the exact call and generation; ordinary head movement is
    /// legal because core completes pending rounds on their original
    /// branches.
    fn image_verification_owner_is_current(
        &self,
        call_id: &ToolCallId,
        owner: &ImageVerificationOwner,
    ) -> bool {
        if (self.tool_routing.tool_runtime.tool_agents.get(call_id) != Some(&owner.cid)
            && self.print_child_owner(call_id) != Some(&owner.cid))
            || self
                .tool_routing
                .tool_runtime
                .pending_tool_providers
                .get(call_id)
                != Some(&owner.connection)
            || self
                .tool_routing
                .tool_runtime
                .tool_turn
                .is_backgrounded(call_id)
            || !self
                .tool_routing
                .tool_runtime
                .pending_tools
                .get(call_id)
                .is_some_and(|tool| {
                    tool.provider_media.is_some()
                        && tool.image_storage == tau_proto::PreparedImageStorage::Blob
                })
        {
            return false;
        }
        self.image_verification_owner(&owner.cid, &owner.connection)
            .is_some_and(|current| current.same_as(owner))
    }

    /// Starts bounded verification only after source, policy, shape, quota and
    /// call-causality checks passed through the normal intake path.
    pub(super) fn begin_tool_image_admission(
        &mut self,
        cid: &AgentId,
        source: &tau_proto::ConnectionId,
        result: ToolResult,
    ) {
        if self
            .tool_routing
            .tool_runtime
            .images
            .contains(&result.call_id)
            || self
                .tool_routing
                .tool_runtime
                .pending_terminal_observations
                .contains_key(&result.call_id)
        {
            return;
        }
        let mut failure = image_admission_error(&result, "durable media admission is unavailable");
        let transcript = self
            .print_child_owner(&result.call_id)
            .is_none()
            .then_some(cid);
        let Some(owner) = self.image_verification_owner(cid, source) else {
            self.publish_terminal_tool_error(transcript, Some(harness_connection_id()), failure);
            return;
        };
        let call_id = result.call_id.clone();
        let live = Arc::new(AtomicBool::new(true));
        let request = ImageVerificationRequest {
            owner: owner.clone(),
            terminal: ImageVerificationTerminal::Tool(Box::new(result)),
            live: Arc::clone(&live),
        };
        let admitted = self
            .runtime_io
            .blob_worker(
                &self.session_runtime.state_dir,
                self.config
                    .accepted_harness_settings
                    .blob_limits
                    .stored_bytes,
            )
            .and_then(|worker| worker.submit_image(request));
        match admitted {
            Ok(()) => {
                self.tool_routing
                    .tool_runtime
                    .tool_turn
                    .clear_background_deadline(&call_id);
                self.tool_routing.tool_runtime.images.pending.insert(
                    call_id,
                    PendingImageAdmission {
                        owner,
                        live,
                        settling: false,
                    },
                );
            }
            Err(error) => {
                live.store(false, Ordering::Release);
                failure.message = image_admission_failure_message(error).to_owned();
                self.publish_terminal_tool_error(
                    transcript,
                    Some(harness_connection_id()),
                    failure,
                );
            }
        }
    }

    /// Physical custody ended before this completion entered the main-loop
    /// queue.
    pub(super) fn complete_image_admission(&mut self, completed: ImageVerificationCompleted) {
        if matches!(
            completed.request.terminal,
            ImageVerificationTerminal::Standalone { .. }
        ) {
            self.complete_compaction_image_admission(completed);
            return;
        }
        let ImageVerificationCompleted {
            request,
            outcome,
            _permit,
        } = completed;
        let ImageVerificationTerminal::Tool(terminal) = request.terminal else {
            unreachable!("standalone completion routed above");
        };
        let call_id = terminal.call_id.clone();
        let matches = self
            .tool_routing
            .tool_runtime
            .images
            .pending
            .get(&call_id)
            .is_some_and(|pending| {
                Arc::ptr_eq(&pending.live, &request.live) && pending.owner.same_as(&request.owner)
            });
        if !matches {
            return;
        }
        let pending = self
            .tool_routing
            .tool_runtime
            .images
            .pending
            .remove(&call_id)
            .expect("matched verification");
        let live = pending.live.swap(false, Ordering::AcqRel);
        if self.print_child_owner(&call_id) == Some(&pending.owner.cid) && !pending.settling {
            let verification =
                if live && self.image_verification_owner_is_current(&call_id, &pending.owner) {
                    outcome.map_err(image_admission_failure_message)
                } else {
                    Err("media preparation failed")
                };
            self.finish_print_child(*terminal, verification);
            return;
        }
        if !live
            || pending.settling
            || !self.image_verification_owner_is_current(&call_id, &pending.owner)
        {
            return;
        }
        let cid = pending.owner.cid;
        let validation = self.validate_owned_tool_result(&cid, &terminal);
        match (outcome, validation) {
            (Ok(()), Ok(())) => {
                let mut result = *terminal;
                self.dedup_tool_result(&cid, &mut result);
                self.publish_terminal_tool_result(
                    Some(&cid),
                    Some(harness_connection_id()),
                    result,
                );
            }
            (Err(error), _) => {
                let error =
                    image_admission_error(&terminal, image_admission_failure_message(error));
                self.publish_terminal_tool_error(Some(&cid), Some(harness_connection_id()), error);
            }
            (_, Err(_)) => {
                let error = image_admission_error(
                    &terminal,
                    "media result rejected by transcript safety validation",
                );
                self.publish_terminal_tool_error(Some(&cid), Some(harness_connection_id()), error);
            }
        }
    }

    /// A committed cancel request must settle this harness-owned phase: the
    /// producer already reported completion and has no remaining work to
    /// cancel.
    pub(super) fn cancel_tool_image_admission(&mut self, call_id: &ToolCallId) {
        let Some(owner) = self.tool_routing.tool_runtime.images.cancel(call_id) else {
            return;
        };
        if !self.image_verification_owner_is_current(call_id, &owner) {
            self.tool_routing.tool_runtime.images.remove(call_id);
            return;
        }
        self.publish_internal_tool_cancellation(&owner.cid, call_id);
    }

    pub(super) fn publish_internal_tool_cancellation(
        &mut self,
        cid: &AgentId,
        call_id: &ToolCallId,
    ) {
        self.publish_internal_tool_cancellation_output(cid, call_id, None);
    }

    /// Settle a cooperative cancellation through the call's selected foreground
    /// or background lane.
    pub(crate) fn publish_internal_tool_cancellation_output(
        &mut self,
        cid: &AgentId,
        call_id: &ToolCallId,
        output: Option<String>,
    ) {
        let tool = self
            .tool_routing
            .tool_runtime
            .pending_tools
            .get(call_id)
            .expect("current call");
        let cancelled = ToolCancelled {
            output,
            captured_output: None,
            presentation: Default::default(),
            call_id: call_id.clone(),
            tool_name: tool.name.clone(),
            tool_type: tool.tool_type,
            display: None,
        };
        // Runtime-only calls (including exec children) have no transcript
        // declaration against which an agent-stamped cancellation can commit.
        if self
            .tool_routing
            .tool_runtime
            .peer_internal_tool_agents
            .contains_key(call_id)
        {
            self.publish_event(
                Some(harness_connection_id()),
                Event::ToolCancelled(cancelled),
            );
            return;
        }
        if self
            .tool_routing
            .tool_runtime
            .tool_turn
            .background_selected(call_id)
        {
            self.handle_background_tool_cancelled(harness_connection_id(), cancelled);
            return;
        }
        let cause = self
            .tool_routing
            .tool_runtime
            .pending_cancellation_observations
            .get(call_id)
            .copied()
            .map_or(tau_proto::ToolTerminalCause::Unknown, |request| {
                tau_proto::ToolTerminalCause::Cancellation { request }
            });
        self.observe_tool_terminal(cid, call_id, cause);
        self.publish_for_agent_from(
            cid,
            Some(harness_connection_id()),
            Event::ToolCancelled(cancelled),
        );
    }

    /// Reuses ordinary causal, logical-quota and current-head admission checks.
    pub(super) fn validate_owned_tool_result(
        &mut self,
        cid: &AgentId,
        result: &ToolResult,
    ) -> Result<(), String> {
        let parent = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| agent.identity.head)
            .map_or(
                tau_core::AgentEventParent::Root,
                tau_core::AgentEventParent::Under,
            );
        self.validate_owned_terminal(cid, parent, &Event::ProviderToolResult(result.clone()))
    }

    /// Only a selected source parent can establish transcript admission.
    /// Recheck grants too: interception, navigation or backpressure may have
    /// delayed publication since the original exec completion.
    pub(super) fn reject_background_media(
        &mut self,
        cid: &AgentId,
        parent: tau_core::AgentEventParent,
        event: &Event,
    ) -> bool {
        let Event::ToolBackgroundResult(result) = event else {
            return false;
        };
        let id = &result.call_id;
        if result.provider_content.is_empty()
            || (result
                .provider_content
                .iter()
                .all(|part| self.print_target(cid, id, part.media()).is_ok())
                && self.validate_owned_terminal(cid, parent, event).is_ok())
        {
            return false;
        }
        // Reject the observed success before selecting its replacement.
        // Otherwise select_background_completion sees a duplicate terminal.
        let runtime = &mut self.tool_routing.tool_runtime;
        if let Some(pending) = runtime.pending_terminal_observations.get_mut(id) {
            pending.append_rejected = true;
            if let Some(receipt) = runtime
                .background_completion_receipts
                .remove(&pending.observation_id)
            {
                runtime
                    .terminal_report_receipts
                    .insert(id.clone(), receipt.received_at);
            }
        }
        self.omit_exec_media(
            cid,
            id.clone(),
            result.tool_name.clone(),
            result.tool_type,
            result.result.clone(),
        );
        true
    }

    fn validate_owned_terminal(
        &mut self,
        cid: &AgentId,
        parent: tau_core::AgentEventParent,
        event: &Event,
    ) -> Result<(), String> {
        let agent = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .ok_or_else(|| "the owning agent is unavailable".to_owned())?;
        let agent_id = agent
            .identity
            .agent_id
            .as_ref()
            .ok_or_else(|| "the owning transcript is unavailable".to_owned())?;
        self.session_runtime
            .agent_store
            .validate_agent_event_at(
                agent_id,
                Some(tau_core::PersistedEventSource::Connection(
                    harness_connection_id().clone(),
                )),
                parent,
                event,
                tau_proto::UnixMicros::now(),
            )
            .map_err(|error| error.to_string())
    }
}

/// Produces a payload-free error without exposing prepared keys or storage
/// paths.
fn image_admission_error(result: &ToolResult, message: &str) -> ToolError {
    ToolError {
        captured_output: None,
        presentation: Default::default(),
        call_id: result.call_id.clone(),
        tool_name: result.tool_name.clone(),
        tool_type: result.tool_type,
        message: message.to_owned(),
        details: None,
        display: None,
        originator: result.originator.clone(),
    }
}

const PREPARED_MEDIA_MISSING: &str = "prepared media blob was not found";
const PREPARED_MEDIA_BUSY: &str = "prepared media storage is busy";
const PREPARED_MEDIA_INTEGRITY: &str = "prepared media failed size or digest verification";
const PREPARED_MEDIA_UNAVAILABLE: &str = "prepared media or durable transcript is unavailable";

/// Closed categories preserve useful diagnostics without fetchable authority.
fn image_admission_failure_message(error: tau_proto::BlobError) -> &'static str {
    match error {
        tau_proto::BlobError::NotFound => PREPARED_MEDIA_MISSING,
        tau_proto::BlobError::Busy => PREPARED_MEDIA_BUSY,
        tau_proto::BlobError::Integrity => PREPARED_MEDIA_INTEGRITY,
        tau_proto::BlobError::Invalid => "prepared media or retention metadata was rejected",
        tau_proto::BlobError::Io => "prepared media storage I/O failed",
        tau_proto::BlobError::Unavailable
        | tau_proto::BlobError::Permission
        | tau_proto::BlobError::SessionMismatch => PREPARED_MEDIA_UNAVAILABLE,
    }
}

/// Translate exact utility identifiers and verifier messages to fixed callback
/// text. Child diagnostics, presentation, and unrecognized text stay private.
pub(super) fn print_failure_message(message: &str) -> &'static str {
    match message {
        "media-blob-not-found" => "media blob not found",
        "media-read-busy" => "media reader busy; try again",
        "invalid-blob-reference" => "invalid media blob key",
        "invalid-image-arguments" => "invalid image arguments",
        "invalid-image-region" => "invalid image crop region",
        "image-region-out-of-bounds" => "image crop is outside the oriented source",
        "media-source-limit-exceeded" | "image-limit-exceeded" | "audio-limit-exceeded" => {
            "media exceeds an inspection size limit"
        }
        "image-decode-failed" => "could not decode or prepare image",
        "unsupported-audio-format" => "unsupported audio format",
        PREPARED_MEDIA_MISSING => PREPARED_MEDIA_MISSING,
        PREPARED_MEDIA_BUSY => PREPARED_MEDIA_BUSY,
        PREPARED_MEDIA_INTEGRITY => PREPARED_MEDIA_INTEGRITY,
        PREPARED_MEDIA_UNAVAILABLE => PREPARED_MEDIA_UNAVAILABLE,
        _ => "media preparation failed",
    }
}
