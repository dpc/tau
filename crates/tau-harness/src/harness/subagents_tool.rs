//! Harness-owned `agent_start`, `wait`, `cancel`, and `message` tools.
//!
//! Watch provider and work-status notifications follow `SPEC-agent-watch`.
//! Cross-session delivery and sender authentication follow
//! `SPEC-tau-harness-peer-routing`.

use std::sync as path_std_sync;
use std::sync::{atomic as path_std_sync_atomic, mpsc as path_std_sync_mpsc};

use path_crate_harness::start_coordinator::StartPhase;

use crate::agent::DeliveryDeadlineKind;
use crate::background_completion_outcome::BackgroundErrorOutcome;
use crate::harness::SessionGeneration;
use crate::{harness as path_crate_harness, runtime_dir as path_crate_runtime_dir};

mod wait_activation;
mod wait_tracker;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use tau_config::settings::WaitTimeoutBounds;
use tau_proto::{
    AgentContextKey, AgentContextValue, AgentId, AgentMessageReceived, AgentMessageSent,
    AgentWatchUpdateCause, AgentWatchesUpdated, CborValue, Event, ToolBackgroundError,
    ToolBackgroundResult, ToolCallId, ToolCallRef, ToolError, ToolName, ToolResult, ToolResultKind,
    ToolType,
};
use wait_activation::{WaitActivation, WaitActivationSource};
use wait_tracker::{
    CompletionNotice, WaitReply, WaitReplyKind, WaitRequest, WaitTarget, WaitTracker,
    normalized_wait_timeout_minutes_inner, parse_wait_args_with_bounds, wait_error_reply,
    wait_input_available_reply, wait_interrupted_any_reply, wait_interrupted_reply,
    wait_timeout_args,
};
pub(crate) use wait_tracker::{InstalledWaitKind, PendingWaitSettlement};

/// Runtime barrier that delays topology pruning until every lifecycle append
/// reaches a terminal commit or failure outcome.
pub(crate) struct PendingWatchRetirement {
    deliveries: HashMap<tau_proto::AgentMessageId, PendingWatchRetirementDelivery>,
}

struct PendingWatchRetirementDelivery {
    watcher_id: tau_proto::AgentId,
    outcome: WatchRetirementDeliveryOutcome,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum WatchRetirementDeliveryOutcome {
    Pending,
    Committed,
    Failed,
}

use crate::error::HarnessError;
use crate::event::{
    ExternalMessageDeliveryError, ExternalMessageToolCompletedCommand, HarnessCommand, HarnessEvent,
};
use crate::harness::interception::{
    ConversationHeadSync, PostCommitContinuation, WatchRetirementCompletion,
};
use crate::harness::{
    AgentMessageRecipientStatus, AgentToolCall, BackgroundCompletionPromptMode, Harness,
    PendingExternalAgentMessageAuth,
};

/// Maximum overdue long-wait occurrences published in one scheduler cycle.
pub(super) const MAX_WORK_WAIT_THRESHOLDS_PER_RUNTIME_CYCLE: usize = 64;

/// Compact delayed materialization for crossings captured before later events.
pub(crate) struct PendingLongWaitNotifications {
    /// Watched sender whose wait crossed the thresholds.
    sender_id: String,
    /// Working epoch at the crossing cut.
    status_epoch: tau_proto::AgentWorkStatusEpoch,
    /// Watch subscriptions present at the crossing cut.
    recipients: Vec<(String, String)>,
    /// Crossed thresholds awaiting per-recipient publication.
    thresholds: crate::agent::CrossedWaitThresholds,
    /// Threshold currently being materialized across recipients.
    current_threshold: Option<u32>,
    /// Next recipient for the current threshold.
    recipient_index: usize,
}

impl PendingLongWaitNotifications {
    /// Retain matching recipients without rewinding the in-progress threshold.
    ///
    /// Returns whether any materialization remains.
    fn retain_recipients(&mut self, retain: impl Fn(&(String, String)) -> bool + Copy) -> bool {
        let removed_before_cursor = self
            .recipients
            .iter()
            .take(self.recipient_index)
            .filter(|recipient| !retain(recipient))
            .count();
        self.recipients.retain(|recipient| retain(recipient));
        if self.recipients.is_empty() {
            return false;
        }
        self.recipient_index = self.recipient_index.saturating_sub(removed_before_cursor);
        if self.current_threshold.is_some() && self.recipients.len() <= self.recipient_index {
            self.recipient_index = 0;
            self.current_threshold = None;
        }
        self.current_threshold.is_some() || !self.thresholds.is_empty()
    }
}

fn provider_status_attempt(state: &tau_proto::AgentWatchProviderState) -> Option<u32> {
    match state {
        tau_proto::AgentWatchProviderState::Retrying { attempt, .. }
        | tau_proto::AgentWatchProviderState::RecoveringContext { attempt }
        | tau_proto::AgentWatchProviderState::TerminalError { attempt, .. }
        | tau_proto::AgentWatchProviderState::TerminalIncomplete { attempt, .. } => Some(*attempt),
        tau_proto::AgentWatchProviderState::Blocked { .. }
        | tau_proto::AgentWatchProviderState::DispatchUncertain { .. } => None,
    }
}

fn provider_status_update_is_stale(
    current: &tau_proto::AgentWatchProviderStatusNotification,
    next: &tau_proto::AgentWatchProviderStatusNotification,
) -> bool {
    if next.turn_generation < current.turn_generation {
        return true;
    }
    if next.turn_generation != current.turn_generation
        || next.agent_prompt_id != current.agent_prompt_id
    {
        return false;
    }
    if matches!(
        current.state,
        tau_proto::AgentWatchProviderState::TerminalIncomplete { .. }
    ) {
        return true;
    }
    if matches!(
        (&current.state, &next.state),
        (
            tau_proto::AgentWatchProviderState::TerminalError { .. },
            tau_proto::AgentWatchProviderState::Retrying { .. }
                | tau_proto::AgentWatchProviderState::TerminalError { .. }
        )
    ) {
        return true;
    }
    matches!(
        (
            provider_status_attempt(&current.state),
            provider_status_attempt(&next.state)
        ),
        (Some(current_attempt), Some(next_attempt)) if next_attempt < current_attempt
    )
}

/// Model-visible name of the harness-owned wait tool.
pub(crate) const WAIT_TOOL_NAME: &str = "wait";

/// Returns the normalized effective input-wait timeout in minutes.
///
/// An absent `timeout_minutes` selects background-completion waiting and
/// returns `None`. A positive integer selects activating-input waiting and is
/// clamped to the built-in configuration bounds. Zero, negative, non-integer,
/// unknown, or conflicting arguments return an error rather than choosing a
/// wait mode implicitly.
pub fn normalized_wait_timeout_minutes(arguments: &CborValue) -> Result<Option<u64>, String> {
    normalized_wait_timeout_minutes_with_bounds(arguments, WaitTimeoutBounds::built_in())
}

/// Returns the normalized effective input-wait timeout using inclusive
/// configuration bounds in whole minutes.
///
/// An absent `timeout_minutes` remains a background-completion wait and returns
/// `None`.
pub(crate) fn normalized_wait_timeout_minutes_with_bounds(
    arguments: &CborValue,
    input_wait_timeout_bounds: WaitTimeoutBounds,
) -> Result<Option<u64>, String> {
    normalized_wait_timeout_minutes_inner(arguments, input_wait_timeout_bounds)
}
#[cfg(test)]
pub(crate) use crate::message_tool_display::MESSAGE_TOOL_NAME;
#[derive(Default)]
pub(crate) struct SubagentToolState {
    /// Independent journals can use the same display ID before an agent is
    /// imported.
    by_owner: HashMap<AgentId, WaitTracker>,
    /// Configured empty projection for reads before an owner's first call.
    empty: WaitTracker,
}

impl SubagentToolState {
    /// Creates state whose activating-input waits use the supplied inclusive
    /// timeout bounds in whole minutes.
    pub(crate) fn with_input_wait_timeout_bounds(
        input_wait_timeout_bounds: WaitTimeoutBounds,
    ) -> Self {
        Self {
            by_owner: HashMap::new(),
            empty: WaitTracker::with_input_wait_timeout_bounds(input_wait_timeout_bounds),
        }
    }

    fn tracker(&self, owner: &AgentId) -> &WaitTracker {
        self.by_owner.get(owner).unwrap_or(&self.empty)
    }

    fn tracker_mut(&mut self, owner: &AgentId) -> &mut WaitTracker {
        self.by_owner.entry(owner.clone()).or_insert_with(|| {
            WaitTracker::with_input_wait_timeout_bounds(self.empty.input_wait_timeout_bounds())
        })
    }
}

static NEXT_AGENT_MESSAGE_SEQUENCE: AtomicU64 = AtomicU64::new(1);
pub(crate) const EXTERNAL_AGENT_MESSAGE_AUTH_TIMEOUT: Duration = Duration::from_secs(25);
pub(crate) const EXTERNAL_AGENT_MESSAGE_RESULT_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_OUTBOUND_PEER_IO_JOBS: usize = 16;
pub(super) const MAX_INBOUND_PEER_AUTH_JOBS: usize = 16;
const MAX_INBOUND_PEER_AUTH_JOBS_PER_CONNECTION: usize = 2;
const MAX_EXTERNAL_AGENT_MESSAGE_BYTES: usize = 64 * 1024;
// Admission contract: SPEC-tau-harness-peer-routing.
const MAX_QUEUED_PEER_INPUTS_PER_AGENT: usize = 32;
const MAX_QUEUED_PEER_BYTES_PER_AGENT: usize = 256 * 1024;
const MAX_ACCEPTED_PEER_INPUTS_PER_MINUTE: usize = 60;

/// Durable non-inheritable metadata key identifying peer-created endpoints.
pub(crate) const PEER_ENTRYPOINT_AGENT_METADATA_KEY: &str = "tau.peer_entrypoint_endpoint";
/// Durable non-inheritable metadata key identifying a serve bootstrap
/// generation.
pub(crate) const BOOTSTRAP_PROMPT_AGENT_METADATA_KEY: &str = "tau.bootstrap_prompt";
const INTER_SESSION_UNAVAILABLE: &str = "target session is unavailable for inter-session messaging";

/// Returns the peer admission weight of one persisted external message.
pub(super) fn external_agent_message_admission_bytes(
    message: &tau_proto::AgentMessageReceived,
) -> usize {
    external_agent_message_parts_bytes(
        &message.message,
        message.sender_notice.as_ref(),
        message.recipient_notice.as_ref(),
    )
}

fn external_agent_message_parts_bytes(
    message: &tau_proto::ContextMessage,
    sender_notice: Option<&tau_proto::InterSessionNotice>,
    recipient_notice: Option<&tau_proto::InterSessionNotice>,
) -> usize {
    [sender_notice, recipient_notice]
        .into_iter()
        .flatten()
        .fold(message.content_bytes(), |bytes, part| {
            bytes.saturating_add(part.notice().content_bytes())
        })
}

/// Select the bounded watcher-visible response for one completed delegation.
///
/// `StartAgentResult` exposes only raw failure prose, not a sanitized
/// structured category, so failures deliberately omit the diagnostic.
pub(crate) fn start_agent_result_watch_message(
    result: &tau_proto::StartAgentResult,
) -> Option<String> {
    if result
        .error
        .as_deref()
        .is_some_and(|error| !error.trim().is_empty())
    {
        Some("agent operation failed".to_owned())
    } else {
        (!result.text.trim().is_empty()).then(|| result.text.clone())
    }
}

/// Internal bare-entrypoint resolution error.
///
/// Local callers retain a diagnostic. Remote callers receive only the bounded
/// classification, never this diagnostic.
pub(crate) enum PeerEntrypointResolutionError {
    NoReceiver,
    Rejected(String),
}

impl PeerEntrypointResolutionError {
    pub(crate) fn failure(&self) -> tau_proto::ExternalAgentMessageFailure {
        match self {
            Self::NoReceiver => tau_proto::ExternalAgentMessageFailure::NoInterSessionReceiver,
            Self::Rejected(_) => tau_proto::ExternalAgentMessageFailure::Rejected,
        }
    }

    pub(super) fn into_diagnostic(self) -> String {
        match self {
            Self::NoReceiver => INTER_SESSION_UNAVAILABLE.to_owned(),
            Self::Rejected(diagnostic) => diagnostic,
        }
    }
}

/// Build a content-free external-message rejection response.
fn external_agent_message_failure_result(
    request_id: String,
    failure: tau_proto::ExternalAgentMessageFailure,
) -> tau_proto::ExternalAgentMessageResult {
    tau_proto::ExternalAgentMessageResult {
        review_recipient: None,
        request_id,
        failure: Some(failure),
        recipient_id: None,
        started: false,
    }
}

static PEER_IO_ADMISSION: LazyLock<Mutex<PeerIoAdmission>> =
    LazyLock::new(|| Mutex::new(PeerIoAdmission::default()));
static ACTIVE_RUNTIME_LOOKUPS: path_std_sync::atomic::AtomicUsize =
    path_std_sync_atomic::AtomicUsize::new(0);

#[derive(Default)]
struct PeerIoAdmission {
    outbound: usize,
    inbound: usize,
    inbound_by_connection: HashMap<tau_proto::ConnectionId, usize>,
}

enum PeerIoPermitKind {
    Outbound,
    Inbound(tau_proto::ConnectionId),
}

pub(crate) struct PeerIoPermit(PeerIoPermitKind);

struct RuntimeLookupPermit;

impl RuntimeLookupPermit {
    fn try_acquire() -> Option<Self> {
        #[allow(
            deprecated,
            reason = "AtomicUsize::try_update requires Rust 1.95, above the workspace MSRV"
        )]
        ACTIVE_RUNTIME_LOOKUPS
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |active| {
                (active < MAX_OUTBOUND_PEER_IO_JOBS).then_some(active + 1)
            })
            .ok()
            .map(|_| Self)
    }
}

impl Drop for RuntimeLookupPermit {
    fn drop(&mut self) {
        ACTIVE_RUNTIME_LOOKUPS.fetch_sub(1, Ordering::AcqRel);
    }
}

impl PeerIoPermit {
    fn outbound() -> Option<Self> {
        let mut admission = PEER_IO_ADMISSION
            .lock()
            .expect("peer I/O admission poisoned");
        (admission.outbound < MAX_OUTBOUND_PEER_IO_JOBS).then(|| {
            admission.outbound += 1;
            Self(PeerIoPermitKind::Outbound)
        })
    }

    fn inbound(connection_id: tau_proto::ConnectionId) -> Option<Self> {
        let mut admission = PEER_IO_ADMISSION
            .lock()
            .expect("peer I/O admission poisoned");
        let per_connection = admission
            .inbound_by_connection
            .get(&connection_id)
            .copied()
            .unwrap_or(0);
        if admission.inbound >= MAX_INBOUND_PEER_AUTH_JOBS
            || MAX_INBOUND_PEER_AUTH_JOBS_PER_CONNECTION <= per_connection
        {
            return None;
        }
        admission.inbound += 1;
        *admission
            .inbound_by_connection
            .entry(connection_id.clone())
            .or_default() += 1;
        Some(Self(PeerIoPermitKind::Inbound(connection_id)))
    }
}

impl Drop for PeerIoPermit {
    fn drop(&mut self) {
        let mut admission = PEER_IO_ADMISSION
            .lock()
            .expect("peer I/O admission poisoned");
        match &self.0 {
            PeerIoPermitKind::Outbound => admission.outbound -= 1,
            PeerIoPermitKind::Inbound(connection_id) => {
                admission.inbound -= 1;
                let count = admission
                    .inbound_by_connection
                    .get_mut(connection_id)
                    .expect("inbound peer I/O connection count missing");
                *count -= 1;
                if *count == 0 {
                    admission.inbound_by_connection.remove(connection_id);
                }
            }
        }
    }
}

fn build_agent_message_id(
    sender_id: &AgentId,
    timestamp: tau_proto::UnixMicros,
    sequence: u64,
) -> tau_proto::AgentMessageId {
    tau_proto::AgentMessageId::parse(format!(
        "msg-{}-{}-{}",
        sender_id.as_str(),
        timestamp.get(),
        sequence
    ))
    .expect("Tau-generated agent message id must be valid")
}

pub(super) fn next_agent_message_id(sender_id: &AgentId) -> tau_proto::AgentMessageId {
    build_agent_message_id(
        sender_id,
        tau_proto::UnixMicros::now(),
        NEXT_AGENT_MESSAGE_SEQUENCE.fetch_add(1, Ordering::Relaxed),
    )
}

impl Harness {
    /// Returns the inclusive effective bounds for activating-input `wait`
    /// calls.
    pub(crate) fn input_wait_timeout_bounds(&self) -> WaitTimeoutBounds {
        self.agent_runtime
            .subagents
            .empty
            .input_wait_timeout_bounds()
    }

    /// Return the installed wait mode used by notification delivery scheduling.
    pub(crate) fn installed_notification_wait_kind(
        &self,
        owner: &AgentId,
    ) -> Option<InstalledWaitKind> {
        self.agent_runtime
            .subagents
            .tracker(owner)
            .installed_wait_kind(owner)
    }

    /// Normalize an activating-input wait timeout with this harness's validated
    /// configuration.
    pub(crate) fn normalized_input_wait_timeout_minutes(
        &self,
        arguments: &CborValue,
    ) -> Result<Option<u64>, String> {
        normalized_wait_timeout_minutes_with_bounds(arguments, self.input_wait_timeout_bounds())
    }

    #[cfg(test)]
    pub(crate) fn register_harness_tools(&mut self) {
        let mut handlers = self.tool_routing.internal_tool_handlers.clone();
        handlers.push(Arc::new(TestBuiltinTools));
        self.install_internal_tool_handlers(handlers);
    }

    pub(crate) fn publish_delegate_roles_context(&mut self) {
        let roles: Vec<_> = self
            .visible_available_delegate_roles()
            .into_iter()
            .map(|info| {
                let description = info
                    .role_description
                    .as_deref()
                    .filter(|description| !description.is_empty())
                    .unwrap_or(&info.description);
                serde_json::json!({
                    "name": info.name,
                    "description": description,
                })
            })
            .collect();
        let agent_ids: Vec<_> = self
            .agent_runtime
            .agent_registry
            .agents
            .values()
            .filter_map(|agent| agent.identity.agent_id.clone())
            .collect();
        for agent_id in agent_ids {
            self.prompt_coordination
                .context_discovery
                .agent_context
                .publish(
                    agent_id,
                    AgentContextKey::new("delegate_roles"),
                    crate::harness::harness_connection_id().clone(),
                    "harness".to_owned(),
                    AgentContextValue(serde_json::Value::Array(roles.clone())),
                );
        }
    }

    /// Return the visible delegate roles that can resolve to a current model.
    ///
    /// The built-in prompt catalog and provider-visible `agent_start`
    /// description use this same selection.
    pub(crate) fn visible_available_delegate_role_names(&self) -> Vec<String> {
        self.visible_available_delegate_roles()
            .into_iter()
            .map(|info| info.name)
            .collect()
    }

    /// Return the sorted visible delegate role catalog for the current model
    /// registry.
    fn visible_available_delegate_roles(&self) -> Vec<tau_proto::HarnessRoleInfo> {
        let mut roles: Vec<_> = crate::model::role_infos(
            &self.config.accepted_harness_settings.provider_aliases,
            &self.provider_runtime.model_info,
            &self.config.available_roles,
            &self.provider_runtime.available_models,
        )
        .into_iter()
        .filter(|info| {
            self.config
                .available_roles
                .get(&info.name)
                .is_some_and(|role| role.visible != Some(false))
        })
        .filter(|info| {
            crate::model::model_for_role(
                &self.config.accepted_harness_settings.provider_aliases,
                &self.provider_runtime.model_info,
                &self.config.available_roles,
                &info.name,
            )
            .is_some()
        })
        .collect();
        roles.sort_by(|a, b| a.name.cmp(&b.name));
        roles
    }

    /// Reset retained wait correlation before dispatching a reused call ID.
    pub(crate) fn record_wait_tool_request(&mut self, call_id: &ToolCallId) {
        if let Some(tool) = self.tool_routing.tool_runtime.pending_tools.get(call_id) {
            let Some(owner) = self.wait_owner_for_call(call_id) else {
                return;
            };
            self.agent_runtime
                .subagents
                .tracker_mut(&owner)
                .record_tool_invoke(call_id.clone(), tool.name.clone(), owner);
        }
    }

    /// Register a restored placeholder as waitable until repair commits.
    pub(super) fn restore_wait_background_placeholder(
        &mut self,
        owner: &AgentId,
        call: &tau_core::BackgroundToolPlaceholder,
    ) {
        self.agent_runtime
            .subagents
            .tracker_mut(owner)
            .restore_background_placeholder(
                call.call_id.clone(),
                call.tool_name.clone(),
                owner.clone(),
            );
    }

    /// Retain the exact provider declaration before runtime dispatch.
    pub(crate) fn record_wait_tool_call_ref(
        &mut self,
        owner: &AgentId,
        call_id: ToolCallId,
        call_ref: ToolCallRef,
    ) {
        if let Some(previous_ref) = self
            .agent_runtime
            .subagents
            .tracker(owner)
            .call_ref(&call_id)
            && previous_ref != call_ref
            && self
                .agent_runtime
                .subagents
                .tracker(owner)
                .exact_all_reserves_call_ref(&call_id, previous_ref)
        {
            self.release_background_completion_prompt_suppression(owner, &call_id);
        }
        self.agent_runtime
            .subagents
            .tracker_mut(owner)
            .reset_call_ref(call_id, call_ref);
    }

    /// Returns the exact provider declaration for a tracked runtime call.
    pub(crate) fn wait_tool_call_ref(
        &self,
        owner: &AgentId,
        call_id: &ToolCallId,
    ) -> Option<ToolCallRef> {
        self.agent_runtime
            .subagents
            .tracker(owner)
            .call_ref(call_id)
    }

    /// Returns the canonical terminal retained for a completed waitable call.
    pub(crate) fn wait_tool_terminal_observation(
        &self,
        owner: &AgentId,
        call_id: &ToolCallId,
    ) -> Option<tau_proto::ObservationId> {
        self.agent_runtime
            .subagents
            .tracker(owner)
            .terminal_observation(call_id)
    }

    /// Return a retained wait target's visible name only for its owning agent.
    pub(crate) fn wait_target_tool_name(
        &self,
        owner: &AgentId,
        target: &ToolCallId,
    ) -> Option<ToolName> {
        let tracker = self.agent_runtime.subagents.tracker(owner);
        tracker
            .call_is_owned_by(target, owner)
            .then(|| tracker.call_tool_name(target))
            .flatten()
    }

    /// Reports whether the wait projection tracks one pending tool call.
    #[cfg(test)]
    pub(crate) fn wait_tracks_call_for_test(&self, call_id: &ToolCallId) -> bool {
        self.agent_runtime
            .subagents
            .by_owner
            .values()
            .any(|tracker| tracker.tracks_call(call_id))
    }

    /// Record one tool result with its canonical terminal observation, when
    /// any.
    pub(crate) fn record_wait_tool_result(
        &mut self,
        result: &ToolResult,
        terminal: Option<tau_proto::ObservationId>,
    ) {
        let Some(owner) = self.wait_owner_for_call(&result.call_id) else {
            return;
        };
        let replies = self
            .agent_runtime
            .subagents
            .tracker_mut(&owner)
            .record_tool_result(result, owner, terminal);
        self.synchronize_work_waits();
        self.publish_wait_replies(replies);
    }

    /// Record one tool error with its canonical terminal observation, when any.
    pub(crate) fn record_wait_tool_error(
        &mut self,
        error: &ToolError,
        terminal: Option<tau_proto::ObservationId>,
    ) {
        let Some(owner) = self.wait_owner_for_call(&error.call_id) else {
            return;
        };
        let replies = self
            .agent_runtime
            .subagents
            .tracker_mut(&owner)
            .record_tool_error(error, owner, terminal);
        self.synchronize_work_waits();
        self.publish_wait_replies(replies);
    }

    /// Record one background result with its canonical terminal observation.
    pub(crate) fn record_wait_background_result(
        &mut self,
        owner: &AgentId,
        result: ToolBackgroundResult,
        terminal: Option<tau_proto::ObservationId>,
    ) {
        let replies = self
            .agent_runtime
            .subagents
            .tracker_mut(owner)
            .record_background_result(result, owner.clone(), terminal);
        self.synchronize_work_waits();
        self.publish_wait_replies(replies);
    }

    /// Record one background error with its canonical terminal observation.
    pub(crate) fn record_wait_background_error(
        &mut self,
        owner: &AgentId,
        error: ToolBackgroundError,
        terminal: Option<tau_proto::ObservationId>,
        outcome: BackgroundErrorOutcome,
    ) {
        let replies = self
            .agent_runtime
            .subagents
            .tracker_mut(owner)
            .record_background_error(error, owner.clone(), terminal, outcome);
        self.synchronize_work_waits();
        self.publish_wait_replies(replies);
    }

    /// Record that runtime prompt policy would have queued a reserved plural
    /// member's completion notice.
    pub(crate) fn record_wait_exact_all_notice_blocked(
        &mut self,
        owner: &AgentId,
        call_id: &ToolCallId,
    ) {
        self.agent_runtime
            .subagents
            .tracker_mut(owner)
            .record_exact_all_notice_blocked(call_id);
    }

    /// Consume a terminal that a harness-owned control continuation delivered
    /// directly instead of retaining it for `wait`.
    pub(crate) fn consume_wait_background_completion(
        &mut self,
        owner: &AgentId,
        call_id: &ToolCallId,
    ) {
        let source_call = self
            .agent_runtime
            .subagents
            .tracker(owner)
            .call_ref(call_id);
        let source_terminal = self
            .agent_runtime
            .subagents
            .tracker(owner)
            .terminal_observation(call_id);
        self.agent_runtime
            .subagents
            .tracker_mut(owner)
            .consume_completed_call(call_id);
        if source_terminal.is_some_and(|terminal| {
            self.wait_background_terminal_is_consumed(owner, call_id, terminal)
        }) {
            // A control continuation may consume before the unsolicited notice
            // is due. Retire only this generation, not a reused display ID's
            // separately retained completion.
            self.remove_pending_background_completion_notice(
                owner,
                call_id,
                source_call,
                source_terminal,
            );
        }
        self.retire_consumed_background_completion_targets();
        self.synchronize_work_waits();
    }

    /// Check whether synchronous wait publication already consumed this exact
    /// background terminal before its completion continuation resumes.
    pub(super) fn wait_background_terminal_is_consumed(
        &self,
        owner: &AgentId,
        call_id: &ToolCallId,
        terminal: tau_proto::ObservationId,
    ) -> bool {
        self.agent_runtime
            .subagents
            .tracker(owner)
            .terminal_is_consumed(call_id, terminal)
    }

    /// Notice routing must not outlive its retained output.
    /// Pending wait terminals have their own publication and tool-work owners.
    pub(super) fn retire_consumed_background_completion_targets(&mut self) {
        let retained: HashSet<_> = self
            .agent_runtime
            .subagents
            .by_owner
            .values()
            .flat_map(WaitTracker::retained_completions)
            .collect();
        let runtime = &mut self.tool_routing.tool_runtime;
        runtime
            .background_completion_targets
            .retain(|call_id, owner| retained.contains(&(&*owner, call_id)));
        runtime
            .background_completion_receipts
            .retain(|terminal, (owner, call_id, _)| {
                retained.contains(&(&*owner, &*call_id))
                    || runtime
                        .pending_background_completions
                        .get(call_id)
                        .is_some_and(|pending| pending.terminal == Some(*terminal))
            });
    }

    /// Enumerate an agent's unread completions, including wait-only cold
    /// restores.
    pub(super) fn retained_wait_completion_call_ids<'a>(
        &'a self,
        owner: &'a AgentId,
    ) -> impl Iterator<Item = &'a ToolCallId> {
        self.agent_runtime
            .subagents
            .tracker(owner)
            .retained_completion_call_ids_for_owner(owner)
    }

    /// Only an unreserved current-generation canonical background terminal can
    /// be recovered by ordinary restore. Older released generations and active
    /// plural publications retain their no-discard protection.
    pub(super) fn idle_recoverable_background_completion(
        &self,
        call_id: &ToolCallId,
        owner: &AgentId,
    ) -> bool {
        let tracker = self.agent_runtime.subagents.tracker(owner);
        if !tracker.idle_recoverable_background_completion(call_id, owner) {
            return false;
        }
        let Some((call_ref, _terminal)) = tracker.completed_call_identity_if_owned(call_id, owner)
        else {
            return false;
        };
        let Some(agent) = self.agent_runtime.agent_registry.agents.get(owner) else {
            return false;
        };
        agent.identity.agent_id.as_ref().is_some_and(|agent_id| {
            self.session_runtime
                .agent_store
                .agent(agent_id.as_str())
                .is_some_and(|tree| tree.tool_call_is_on_branch(call_ref, agent.identity.head))
        })
    }

    /// Commit plural wait consumption after its canonical wait terminal
    /// successfully publishes.
    pub(crate) fn commit_exact_all_wait_terminal(
        &mut self,
        owner: &AgentId,
        wait_call_id: &ToolCallId,
    ) {
        let (consumed, replies) = self
            .agent_runtime
            .subagents
            .tracker_mut(owner)
            .commit_exact_all_wait(wait_call_id);
        for call_id in consumed {
            self.tool_routing
                .tool_runtime
                .suppressed_background_completion_prompts
                .remove(&(owner.clone(), call_id.clone()));
        }
        self.retire_consumed_background_completion_targets();
        self.synchronize_work_waits();
        self.publish_wait_replies(replies);
    }

    fn unsuppress_background_completion_notice(
        &mut self,
        owner: &AgentId,
        notice: CompletionNotice,
    ) {
        self.tool_routing
            .tool_runtime
            .suppressed_background_completion_prompts
            .remove(&(owner.clone(), notice.call_id.clone()));
        if let Some(cid) = self
            .tool_routing
            .tool_runtime
            .background_completion_targets
            .get(&notice.call_id)
            .filter(|cid| *cid == owner)
            .cloned()
        {
            self.queue_background_completion_prompt_with_source(
                &cid,
                &notice.call_id,
                Some(notice.source_terminal),
                Some(notice.source_call),
            );
        }
    }

    /// Report retained completion state for deterministic harness regressions.
    #[cfg(test)]
    pub(crate) fn wait_completion_is_retained_for_test(
        &self,
        owner: &AgentId,
        call_id: &ToolCallId,
    ) -> bool {
        self.agent_runtime
            .subagents
            .tracker(owner)
            .completed_call_is_owned_by(call_id, owner)
    }

    /// Retire every wait-tracker entry owned by an unloading agent.
    ///
    /// Returns every retired source or wait call ID for outer tool cleanup.
    pub(crate) fn discard_wait_owner_before_teardown(
        &mut self,
        owner: &AgentId,
    ) -> Vec<ToolCallId> {
        self.discard_wait_owner_before_teardown_at(owner, Instant::now())
    }

    /// Retire all waits and their derived semantic clock at one teardown cut.
    pub(crate) fn discard_wait_owner_before_teardown_at(
        &mut self,
        owner: &AgentId,
        now: Instant,
    ) -> Vec<ToolCallId> {
        let discarded = self
            .agent_runtime
            .subagents
            .by_owner
            .remove(owner)
            .map_or_else(Vec::new, |mut tracker| tracker.discard_owner(owner));
        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(owner) {
            agent.turn.work_status.retire_wait_at(now);
        }
        discarded
    }

    pub(super) fn wait_owner_for_call(&self, call_id: &ToolCallId) -> Option<AgentId> {
        self.tool_routing
            .tool_runtime
            .tool_agents
            .get(call_id)
            .or_else(|| {
                self.tool_routing
                    .tool_runtime
                    .peer_internal_tool_agents
                    .get(call_id)
            })
            .or_else(|| {
                self.tool_routing
                    .tool_runtime
                    .background_completion_targets
                    .get(call_id)
            })
            .cloned()
    }

    /// Settle runtime accounting and clear one harness-owned internal call.
    pub(crate) fn finish_harness_owned_tool_tracking(&mut self, call_id: &ToolCallId) {
        if let Some(cid) = self
            .tool_routing
            .tool_runtime
            .peer_internal_tool_agents
            .get(call_id)
            .cloned()
        {
            self.tool_routing
                .tool_runtime
                .tool_turn
                .mark_complete(call_id);
            if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
                agent.execution.tools_in_flight = agent.execution.tools_in_flight.saturating_sub(1);
            }
            self.emit_agent_stats_updated(&cid);
        } else {
            self.on_tool_call_complete(call_id.as_str());
        }
        self.clear_tool_call_tracking(call_id.as_str());
    }

    /// Return transcript ownership only for ordinary agent-owned internal
    /// calls with an open durable tool-call node.
    ///
    /// Peer-internal correlation is runtime state and must not graft terminal
    /// facts into a transcript without a matching tool-call node.
    fn harness_owned_terminal_transcript_owner<'a>(
        &self,
        cid: &'a AgentId,
        call_id: &ToolCallId,
    ) -> Option<&'a AgentId> {
        (!self
            .tool_routing
            .tool_runtime
            .peer_internal_tool_agents
            .contains_key(call_id)
            && self.tool_terminal_has_open_durable_owner(cid, call_id))
        .then_some(cid)
    }

    /// Complete waits owned by `owner` after inference-activating input has
    /// been accepted and queued for that same agent.
    pub(crate) fn activate_waits_for(
        &mut self,
        owner: &AgentId,
        activation: tau_proto::ObservationId,
    ) {
        let activation = self.wait_activation(owner, activation);
        let replies = self
            .agent_runtime
            .subagents
            .tracker_mut(owner)
            .activate_waits_for(owner, activation);
        self.synchronize_work_waits();
        self.publish_wait_replies(replies);
    }

    /// Resolve receipt provenance from typed accepted queue items, never text.
    fn wait_activation(
        &self,
        owner: &AgentId,
        observation: tau_proto::ObservationId,
    ) -> WaitActivation {
        use crate::agent::{AgentMessageActivationClass, PendingMessageWakeSource};
        let unknown = WaitActivation {
            observation,
            source: WaitActivationSource::Other,
        };
        let Some(agent) = self.agent_runtime.agent_registry.agents.get(owner) else {
            return unknown;
        };
        let source = if let Some(wake) = agent
            .dispatch
            .pending_message_wakes
            .iter()
            .find(|wake| wake.activation_observation == Some(observation))
        {
            match &wake.source {
                PendingMessageWakeSource::ToolOutput {
                    call_id, terminal, ..
                } => {
                    if *terminal {
                        WaitActivationSource::BackgroundCompletion(Some(call_id.clone()))
                    } else {
                        WaitActivationSource::PartialToolOutput(call_id.clone())
                    }
                }
                PendingMessageWakeSource::AgentMessageReceived {
                    activation_class, ..
                } => match activation_class {
                    AgentMessageActivationClass::OrdinaryAgentInput => {
                        WaitActivationSource::AgentMessage
                    }
                    AgentMessageActivationClass::IsolatedWatchNotification => {
                        WaitActivationSource::WatchNotification
                    }
                },
                PendingMessageWakeSource::ExtensionOutput { .. } => WaitActivationSource::Other,
                PendingMessageWakeSource::MessageFact { .. } => {
                    WaitActivationSource::ExternalMessage
                }
            }
        } else if let Some(prompt) = agent
            .dispatch
            .pending_prompts
            .iter()
            .find(|prompt| prompt.activation_observation == Some(observation))
        {
            WaitActivationSource::from_prompt(prompt)
        } else {
            WaitActivationSource::Other
        };
        WaitActivation {
            observation,
            source,
        }
    }

    /// Owner-wide policy of an installed wait; context capture is unaffected.
    pub(super) fn suppresses_tool_update_wakes(&self, owner: &AgentId) -> bool {
        self.agent_runtime
            .subagents
            .tracker(owner)
            .suppresses_tool_updates(owner)
    }

    /// Drop runtime-only input-wait registration when its owning agent endpoint
    /// is unloaded.
    pub(crate) fn discard_input_wait_for(&mut self, owner: &AgentId) {
        if let Some(tracker) = self.agent_runtime.subagents.by_owner.get_mut(owner) {
            tracker.discard_input_wait_for(owner);
        }
        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(owner) {
            agent.turn.work_status.retire_wait_at(Instant::now());
        }
    }

    /// Return the earliest monotonic deadline among registered input waiters.
    pub(crate) fn next_input_wait_deadline(&self) -> Option<Instant> {
        self.agent_runtime
            .subagents
            .by_owner
            .values()
            .filter_map(WaitTracker::next_input_wait_deadline)
            .min()
    }

    /// Synchronize semantic wait accounting against current tracker ownership.
    pub(crate) fn synchronize_work_waits(&mut self) {
        self.synchronize_work_waits_at(Instant::now());
    }

    /// Synchronize semantic wait accounting at a deterministic monotonic time.
    pub(crate) fn synchronize_work_waits_at(&mut self, now: Instant) {
        self.synchronize_work_wait_clocks_at(now);
        self.capture_crossed_work_wait_thresholds_at(now);
        self.drain_pending_long_wait_notifications_with_budget(
            MAX_WORK_WAIT_THRESHOLDS_PER_RUNTIME_CYCLE,
        );
    }

    /// Synchronize semantic wait clocks without publishing threshold crossings.
    fn synchronize_work_wait_clocks_at(&mut self, now: Instant) {
        for (cid, agent) in &mut self.agent_runtime.agent_registry.agents {
            agent.turn.work_status.synchronize_wait_at(
                self.agent_runtime
                    .subagents
                    .tracker(cid)
                    .installed_wait_kind(cid)
                    .is_some(),
                now,
            );
        }
    }

    /// Return the earliest semantic wait threshold deadline.
    pub(crate) fn next_work_wait_threshold_deadline(&self) -> Option<Instant> {
        self.agent_runtime
            .agent_registry
            .agents
            .values()
            .filter_map(|agent| agent.turn.work_status.next_wait_deadline())
            .min()
    }

    /// Process a bounded number of semantic wait thresholds due by `now`.
    pub(crate) fn process_work_wait_threshold_deadlines(
        &mut self,
        now: Instant,
        budget: usize,
    ) -> usize {
        self.synchronize_work_wait_clocks_at(now);
        self.capture_crossed_work_wait_thresholds_at(now);
        self.drain_pending_long_wait_notifications_with_budget(budget)
    }

    /// Capture all overdue cursors with the subscriptions present at `now`.
    fn capture_crossed_work_wait_thresholds_at(&mut self, now: Instant) {
        let mut captured = Vec::new();
        for agent in self.agent_runtime.agent_registry.agents.values_mut() {
            let Some(thresholds) = agent
                .turn
                .work_status
                .take_all_crossed_wait_thresholds_at(now)
            else {
                continue;
            };
            let Some(sender_id) = agent.identity.agent_id.clone() else {
                continue;
            };
            captured.push((sender_id, agent.turn.work_status.epoch(), thresholds));
        }
        captured.sort_by(|left, right| left.0.cmp(&right.0));
        for (sender_id, status_epoch, thresholds) in captured {
            let recipients = self
                .watchers_for_agent(sender_id.as_str())
                .into_iter()
                .filter_map(|watcher_id| {
                    let subscription_id = self
                        .agent_runtime
                        .agent_watch
                        .subscriptions
                        .get(&(watcher_id.clone(), sender_id.to_string()))?
                        .clone();
                    Some((watcher_id, subscription_id))
                })
                .collect::<Vec<_>>();
            if recipients.is_empty() {
                continue;
            }
            self.agent_runtime
                .agent_watch
                .pending_long_wait_notifications
                .push_back(PendingLongWaitNotifications {
                    sender_id: sender_id.to_string(),
                    status_epoch,
                    recipients,
                    thresholds,
                    current_threshold: None,
                    recipient_index: 0,
                });
        }
    }

    /// Materialize up to `budget` captured recipient occurrences.
    fn drain_pending_long_wait_notifications(&mut self, budget: usize) -> usize {
        let mut processed = 0;
        while processed < budget {
            let Some(batch) = self
                .agent_runtime
                .agent_watch
                .pending_long_wait_notifications
                .front_mut()
            else {
                break;
            };
            if batch.current_threshold.is_none() {
                batch.current_threshold = batch.thresholds.pop_next();
            }
            let Some(threshold_minutes) = batch.current_threshold else {
                self.agent_runtime
                    .agent_watch
                    .pending_long_wait_notifications
                    .pop_front();
                continue;
            };
            let sender_id = batch.sender_id.clone();
            let status_epoch = batch.status_epoch;
            let (watcher_id, subscription_id) = batch.recipients[batch.recipient_index].clone();
            batch.recipient_index += 1;
            if batch.recipients.len() <= batch.recipient_index {
                batch.recipient_index = 0;
                batch.current_threshold = None;
            }
            let batch_complete = batch.current_threshold.is_none() && batch.thresholds.is_empty();
            self.notify_agent_watcher_about_long_wait(
                &sender_id,
                &watcher_id,
                subscription_id,
                status_epoch,
                threshold_minutes,
            );
            processed += 1;
            if batch_complete {
                self.agent_runtime
                    .agent_watch
                    .pending_long_wait_notifications
                    .pop_front();
            }
        }
        processed
    }

    /// Drain against both the caller's limit and the active scheduler budget.
    fn drain_pending_long_wait_notifications_with_budget(&mut self, budget: usize) -> usize {
        let previous_budget = self
            .agent_runtime
            .agent_watch
            .long_wait_materialization_budget;
        let effective = previous_budget.map_or(budget, |remaining| remaining.min(budget));
        // Publication re-enters wait synchronization through post-commit tool
        // settlement. Reserve this entire batch before publishing so nested
        // paths cannot recursively acquire a fresh budget.
        self.agent_runtime
            .agent_watch
            .long_wait_materialization_budget = Some(0);
        let processed = self.drain_pending_long_wait_notifications(effective);
        self.agent_runtime
            .agent_watch
            .long_wait_materialization_budget =
            previous_budget.map(|remaining| remaining.saturating_sub(processed));
        processed
    }

    /// Return whether captured long-wait occurrences still await
    /// materialization.
    pub(crate) fn has_pending_long_wait_notifications(&self) -> bool {
        !self
            .agent_runtime
            .agent_watch
            .pending_long_wait_notifications
            .is_empty()
    }

    /// Return the front backlog cursor and recipients for deterministic tests.
    #[cfg(test)]
    pub(crate) fn pending_long_wait_front_for_test(
        &self,
    ) -> Option<(usize, Vec<(String, String)>)> {
        self.agent_runtime
            .agent_watch
            .pending_long_wait_notifications
            .front()
            .map(|batch| (batch.recipient_index, batch.recipients.clone()))
    }

    /// Drain captured notifications against the active runtime-cycle budget.
    pub(crate) fn drain_pending_long_wait_notifications_for_scheduler(&mut self) -> usize {
        self.drain_pending_long_wait_notifications_with_budget(
            MAX_WORK_WAIT_THRESHOLDS_PER_RUNTIME_CYCLE,
        )
    }

    /// Complete every input waiter due at or before `now`.
    pub(crate) fn process_input_wait_deadlines(&mut self, now: Instant) {
        let replies = self
            .agent_runtime
            .subagents
            .by_owner
            .values_mut()
            .flat_map(|tracker| tracker.expire_input_waits(now))
            .collect();
        self.synchronize_work_waits_at(now);
        self.publish_wait_replies(replies);
    }

    /// Atomically claim an installed harness-owned wait for manual compaction.
    pub(crate) fn claim_wait_for_manual_compaction(
        &mut self,
        owner: &AgentId,
        call_id: &ToolCallId,
    ) -> bool {
        let claimed = self
            .agent_runtime
            .subagents
            .tracker_mut(owner)
            .claim_wait_for_manual_compaction(owner, call_id);
        self.synchronize_work_waits();
        claimed
    }

    /// Restore a claimed wait after its canonical cancellation failed to
    /// append.
    pub(crate) fn rollback_manual_compaction_wait_claim(
        &mut self,
        owner: &AgentId,
        call_id: &ToolCallId,
    ) {
        let replies = self
            .agent_runtime
            .subagents
            .tracker_mut(owner)
            .rollback_manual_compaction_claim(owner, call_id);
        self.synchronize_work_waits();
        self.publish_wait_replies(replies);
    }

    /// Report whether the named wait is already claimed for manual compaction.
    pub(crate) fn wait_claimed_for_manual_compaction(
        &self,
        owner: &AgentId,
        call_id: &ToolCallId,
    ) -> bool {
        self.agent_runtime
            .subagents
            .tracker(owner)
            .wait_claimed_for_manual_compaction(owner, call_id)
    }

    /// Reports whether one agent owns an installed input waiter.
    pub(super) fn input_wait_pending_for(&self, owner: &AgentId) -> bool {
        self.agent_runtime
            .subagents
            .tracker(owner)
            .input_wait_pending_for(owner)
    }

    /// Identify the sole interruptible input waiter for queue-prompt
    /// scheduling.
    pub(super) fn input_wait_call_for(&self, owner: &AgentId) -> Option<&ToolCallId> {
        self.agent_runtime
            .subagents
            .tracker(owner)
            .input_wait_call_for(owner)
    }

    /// Check existing tool lifecycle ownership rather than maintaining a busy
    /// counter.
    pub(super) fn has_active_wait_tracked_calls_for(&self, owner: &AgentId) -> bool {
        self.agent_runtime
            .subagents
            .tracker(owner)
            .has_active_calls_for_owner(owner)
    }

    #[cfg(test)]
    /// Report whether a placeholder has moved this call into waitable
    /// background state.
    pub(crate) fn wait_call_is_backgrounded_for_test(&self, call_id: &ToolCallId) -> bool {
        self.agent_runtime
            .subagents
            .by_owner
            .values()
            .any(|tracker| tracker.is_backgrounded(call_id))
    }

    /// Record cancellation and optionally correlate one canonical terminal.
    pub(crate) fn record_wait_tool_cancelled(
        &mut self,
        owner: &AgentId,
        call_ids: &HashSet<ToolCallId>,
        terminal: Option<(&ToolCallId, tau_proto::ObservationId)>,
    ) {
        let cancelled = self
            .agent_runtime
            .subagents
            .tracker_mut(owner)
            .record_tool_cancelled(call_ids, terminal);
        self.synchronize_work_waits();
        for call_id in cancelled.release_suppression_call_ids {
            self.release_background_completion_prompt_suppression(owner, &call_id);
        }
        for call_id in cancelled.unsuppress_call_ids {
            self.unsuppress_background_completion_prompt(owner, call_id);
        }
        for notice in cancelled.unsuppress_notices {
            self.unsuppress_background_completion_notice(owner, notice);
        }
        for call_id in cancelled.suppress_call_ids {
            self.suppress_background_completion_prompt(owner, call_id);
        }
        self.publish_wait_replies(cancelled.replies);
        if let Some((terminal_call_id, wait_terminal)) = terminal {
            for wait in cancelled
                .cancelled_waits
                .into_iter()
                .filter(|wait| &wait.call_id == terminal_call_id)
            {
                if let (Some(wait_call), Some(wait_observation)) =
                    (wait.call_ref, wait.wait_observation)
                {
                    self.append_best_effort_observation(
                        &wait.owner,
                        tau_proto::ObservationId::random(),
                        Event::AgentToolWaitSettled(tau_proto::AgentToolWaitSettled {
                            wait_observation,
                            wait_call,
                            registration: wait.registration,
                            wait_terminal,
                            outcome: tau_proto::ToolWaitOutcome::Cancelled,
                        }),
                    );
                }
            }
        }
    }

    /// Handle the harness-owned `message` tool call inline.
    /// Publish an agent message after validating sender and recipient state.
    pub(crate) fn publish_agent_message_from_agent(
        &mut self,
        agent_id: &AgentId,
        recipient_id: String,
        message: tau_proto::ContextMessage,
    ) -> Result<tau_proto::AgentMessageId, String> {
        self.publish_agent_delivery_from_agent(
            agent_id,
            recipient_id,
            message,
            tau_proto::AgentMessageKind::Message,
        )
    }

    /// Resolve and publish one current-session bare entrypoint message.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn publish_peer_entrypoint_message_from_agent(
        &mut self,
        conversation_id: &AgentId,
        message: tau_proto::ContextMessage,
        call_id: ToolCallId,
        tool_name: ToolName,
        tool_type: ToolType,
        display: tau_proto::ToolUseState,
        delivery_delay: Option<Duration>,
    ) -> Result<(), String> {
        let received_at = Instant::now();
        self.validate_agent_message_delivery_delay(delivery_delay, received_at)?;
        let sender = self
            .ensure_agent_id_for_agent(conversation_id)
            .ok_or_else(|| "sender agent no longer exists".to_owned())?;
        let sender_id = sender;
        if message.content_bytes() > MAX_EXTERNAL_AGENT_MESSAGE_BYTES {
            return Err("peer message exceeds the 64 KiB limit".to_owned());
        }
        let message_id = next_agent_message_id(&sender_id);
        if self.peer_messaging.pending_external_receive_acks.len() >= MAX_INBOUND_PEER_AUTH_JOBS {
            return Err("peer receive commit queue is busy; retry later".to_owned());
        }
        if self
            .peer_messaging
            .pending_external_receive_acks
            .contains_key(&message_id)
        {
            return Err("peer receive is already pending".to_owned());
        }
        let (recipient_id, started, rate_admitted_at) = self
            .resolve_peer_entrypoint_recipient(&message_id, message.content_bytes())
            .map_err(PeerEntrypointResolutionError::into_diagnostic)?;
        let received = AgentMessageReceived {
            delivery_delay,
            peer_review: None,
            message_id: message_id.clone(),
            sender_id: sender_id.clone(),
            sender_session_id: None,
            cli_origin: None,
            recipient_id: recipient_id.clone(),
            kind: tau_proto::AgentMessageKind::Message,
            watch_provider_status: None,
            watch_work_status: None,
            watch_long_wait: None,
            watch_lifecycle: None,
            sender_notice: None,
            recipient_notice: None,
            message: message.clone(),
        };
        self.peer_messaging.pending_external_receive_acks.insert(
            message_id.clone(),
            crate::harness::PendingExternalReceiveAck {
                session_generation: self.session_runtime.current_session_generation,
                recipient_id: recipient_id.clone(),
                recipient: tau_proto::ExternalAgentMessageRecipient::BareEntrypoint,
                expected_receive: received.clone(),
                canceled: false,
                started,
                rate_admitted_at,
                completion: path_crate_harness::PendingPeerReceiveCompletion::Local {
                    conversation_id: conversation_id.clone(),
                    call_id,
                    tool_name,
                    tool_type,
                    sender_id: sender_id.clone(),
                    message: message.clone(),
                    display: Box::new(display),
                },
            },
        );
        self.publish_agent_receive_at(received, received_at);
        Ok(())
    }

    /// Publish final-response watch content only while the watched sender
    /// remains a live agent endpoint.
    pub(crate) fn publish_agent_watch_response_from_agent(
        &mut self,
        agent_id: &AgentId,
        recipient_id: String,
        message: String,
    ) -> Result<(), String> {
        let sender_id = self
            .ensure_agent_id_for_agent(agent_id)
            .ok_or_else(|| "watched agent no longer exists".to_owned())?;
        if self.agent_message_recipient_status(&sender_id) != AgentMessageRecipientStatus::Live {
            return Err("watched agent is no longer live".to_owned());
        }
        self.publish_agent_delivery_from_agent(
            agent_id,
            recipient_id,
            message.into(),
            tau_proto::AgentMessageKind::WatchResponse,
        )
        .map(|_| ())
    }

    /// Validate and apply one session-local watch relation at the authoritative
    /// production boundary.
    ///
    /// Self-watch is rejected first. Enable then classifies the target as Live,
    /// Stopped, or Unknown before checking only genuinely new edges for a
    /// closing path. Re-enabling an existing edge preserves snapshot behavior;
    /// disable bypasses lifecycle and cycle analysis. Every failure precedes
    /// mutation and event publication.
    ///
    /// See `SPEC-agent-watch` and
    /// `GATE-agent-watch-acyclic-topology`.
    pub(crate) fn try_set_agent_watch(
        &mut self,
        watcher_id: &str,
        watched_agent_id: &str,
        enable: bool,
        cause: AgentWatchUpdateCause,
    ) -> Result<(), String> {
        if watcher_id == watched_agent_id {
            return Err("`agent_id` must identify another agent".to_owned());
        }
        if enable {
            match self.agent_message_recipient_status(watched_agent_id) {
                AgentMessageRecipientStatus::Live => {}
                AgentMessageRecipientStatus::RestoredUnavailable => {
                    return Err(format!(
                        "agent is restored but cannot resume its pre-restart delegation: \
                         `{watched_agent_id}`; start a replacement"
                    ));
                }
                AgentMessageRecipientStatus::Stopped => {
                    return Err(format!("agent is not live: `{watched_agent_id}`"));
                }
                AgentMessageRecipientStatus::Unknown => {
                    return Err(format!("unknown agent: `{watched_agent_id}`"));
                }
            }
            let already_present = self
                .agent_runtime
                .agent_watch
                .forward
                .get(watcher_id)
                .is_some_and(|watched| watched.contains(watched_agent_id));
            if !already_present && self.agent_watch_path_exists(watched_agent_id, watcher_id) {
                return Err(format!(
                    "agent watch would create a cycle: `{watcher_id}` -> `{watched_agent_id}`"
                ));
            }
        }
        self.apply_agent_watch(watcher_id, watched_agent_id, enable, cause);
        Ok(())
    }

    /// Return whether `target_id` is reachable from `start_id` through forward
    /// watch edges.
    ///
    /// Iterative traversal avoids call-stack growth, while visitation also
    /// terminates on deliberately malformed test or invariant-violating
    /// topology.
    pub(crate) fn agent_watch_path_exists(&self, start_id: &str, target_id: &str) -> bool {
        let mut pending = vec![start_id.to_owned()];
        let mut visited = HashSet::new();

        while let Some(agent_id) = pending.pop() {
            if agent_id == target_id {
                return true;
            }
            if !visited.insert(agent_id.clone()) {
                continue;
            }
            if let Some(watched) = self.agent_runtime.agent_watch.forward.get(&agent_id) {
                pending.extend(watched.iter().cloned());
            }
        }
        false
    }

    /// Apply one already-validated session-local watch relation and publish the
    /// authoritative watcher snapshot.
    ///
    /// Production enables reach this helper only from
    /// [`Self::try_set_agent_watch`]. Internal cleanup may call it directly
    /// only for disable.
    fn apply_agent_watch(
        &mut self,
        watcher_id: &str,
        watched_agent_id: &str,
        enable: bool,
        cause: AgentWatchUpdateCause,
    ) {
        if watcher_id == watched_agent_id {
            return;
        }
        if enable {
            let inserted = self
                .agent_runtime
                .agent_watch
                .forward
                .entry(watcher_id.to_owned())
                .or_default()
                .insert(watched_agent_id.to_owned());
            self.agent_runtime
                .agent_watch
                .reverse
                .entry(watched_agent_id.to_owned())
                .or_default()
                .insert(watcher_id.to_owned());
            if inserted {
                let subscription_id = format!(
                    "watch-{}",
                    next_agent_message_id(&crate::parse_agent_id(watcher_id)).as_str()
                );
                self.agent_runtime.agent_watch.subscriptions.insert(
                    (watcher_id.to_owned(), watched_agent_id.to_owned()),
                    subscription_id,
                );
            }
            self.publish_agent_watches_snapshot(watcher_id, Some(watched_agent_id), cause);
            self.notify_agent_watcher_work_status(watcher_id, watched_agent_id, true);
            if let Some(status) = self
                .agent_runtime
                .agent_watch
                .provider_status
                .get(watched_agent_id)
                .cloned()
            {
                self.notify_agent_watcher_provider_status(
                    watcher_id,
                    watched_agent_id,
                    &status,
                    true,
                );
            }
            return;
        } else {
            if let Some(watched) = self.agent_runtime.agent_watch.forward.get_mut(watcher_id) {
                watched.remove(watched_agent_id);
                if watched.is_empty() {
                    self.agent_runtime.agent_watch.forward.remove(watcher_id);
                }
            }
            if let Some(watchers) = self
                .agent_runtime
                .agent_watch
                .reverse
                .get_mut(watched_agent_id)
            {
                watchers.remove(watcher_id);
                if watchers.is_empty() {
                    self.agent_runtime
                        .agent_watch
                        .reverse
                        .remove(watched_agent_id);
                }
            }
            self.retire_agent_watch_subscription(watcher_id, watched_agent_id);
        }
        self.publish_agent_watches_snapshot(watcher_id, Some(watched_agent_id), cause);
    }

    /// Mutate watch topology without validation for focused harness fixtures.
    ///
    /// Production callers must use [`Self::try_set_agent_watch`], except for
    /// internal disable-only cleanup through [`Self::apply_agent_watch`].
    #[cfg(test)]
    pub(crate) fn set_agent_watch(
        &mut self,
        watcher_id: &str,
        watched_agent_id: &str,
        enable: bool,
        cause: AgentWatchUpdateCause,
    ) {
        self.apply_agent_watch(watcher_id, watched_agent_id, enable, cause);
    }

    /// Return a sorted snapshot of current watcher ids for a watched agent.
    pub(crate) fn watchers_for_agent(&self, watched_agent_id: &str) -> Vec<String> {
        self.agent_runtime
            .agent_watch
            .reverse
            .get(watched_agent_id)
            .map(|watchers| watchers.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Project one built-in delegation terminal to its current watchers.
    ///
    /// Query correlation is derived from the loaded worker's durable
    /// originator, so cold restore does not depend on handler-local pending
    /// state.
    pub(crate) fn notify_watchers_about_start_agent_result(
        &mut self,
        result: &tau_proto::StartAgentResult,
    ) {
        let Some(sender_id) = self
            .agent_runtime
            .agent_registry
            .pending_builtin_delegates
            .remove(&result.query_id)
        else {
            return;
        };
        let Some(sender_cid) = self
            .agent_runtime
            .agent_registry
            .agent_routes
            .get(&sender_id)
            .cloned()
        else {
            return;
        };
        let message = start_agent_result_watch_message(result);
        let Some(message) = message else {
            return;
        };
        let mut failed_watchers = Vec::new();
        for watcher_id in self.watchers_for_agent(&sender_id) {
            if self
                .publish_agent_watch_response_from_agent(
                    &sender_cid,
                    watcher_id.clone(),
                    message.clone(),
                )
                .is_err()
            {
                failed_watchers.push(watcher_id);
            }
        }
        for watcher_id in failed_watchers {
            self.prune_agent_watch(&watcher_id, &sender_id);
        }
    }

    /// Return a safe one-line current provider snapshot for an `agent_watch`
    /// tool result. Historical attempts and provider-authored text are
    /// excluded.
    pub(crate) fn agent_watch_provider_status_summary(
        &self,
        watched_agent_id: &str,
    ) -> Option<String> {
        self.agent_runtime
            .agent_watch
            .provider_status
            .get(watched_agent_id)
            .map(|status| crate::prompt::watch_provider_status_summary(&status.state))
    }

    /// Remove a stale watch relation and publish the updated watcher snapshot.
    pub(crate) fn prune_agent_watch(&mut self, watcher_id: &str, watched_agent_id: &str) {
        self.apply_agent_watch(
            watcher_id,
            watched_agent_id,
            false,
            AgentWatchUpdateCause::WatcherPruned,
        );
    }

    /// Retire every watch relation and provider snapshot involving an unloaded
    /// endpoint.
    ///
    /// This operation is idempotent because both the durable unload reaction
    /// and the local removal fallback may observe the same endpoint.
    /// Surviving watchers receive an authoritative replacement snapshot;
    /// the unloaded watcher does not receive another event addressed to it.
    ///
    /// See `SPEC-agent-watch`.
    pub(crate) fn retire_agent_watch_endpoint(
        &mut self,
        agent_id: &str,
        reason: Option<tau_proto::AgentWatchLifecycleReason>,
    ) {
        if self
            .agent_runtime
            .agent_watch
            .pending_retirements
            .contains_key(agent_id)
        {
            return;
        }
        let Some(reason) = reason else {
            self.prune_agent_watch_endpoint(agent_id);
            return;
        };
        let sender_id = crate::parse_agent_id(agent_id);
        let deliveries = self
            .agent_runtime
            .agent_watch
            .reverse
            .get(agent_id)
            .into_iter()
            .flatten()
            .filter(|watcher_id| {
                self.agent_message_recipient_status(watcher_id) == AgentMessageRecipientStatus::Live
            })
            .map(|watcher_id| {
                let watcher_id = crate::parse_agent_id(watcher_id);
                let message_id = next_agent_message_id(&sender_id);
                (message_id, watcher_id)
            })
            .collect::<Vec<_>>();
        if deliveries.is_empty() {
            self.prune_agent_watch_endpoint(agent_id);
            return;
        }
        self.agent_runtime.agent_watch.pending_retirements.insert(
            agent_id.to_owned(),
            PendingWatchRetirement {
                deliveries: deliveries
                    .iter()
                    .map(|(message_id, watcher_id)| {
                        (
                            message_id.clone(),
                            PendingWatchRetirementDelivery {
                                watcher_id: watcher_id.clone(),
                                outcome: WatchRetirementDeliveryOutcome::Pending,
                            },
                        )
                    })
                    .collect(),
            },
        );
        for (message_id, watcher_id) in deliveries {
            let event = Event::AgentMessageReceived(AgentMessageReceived {
                delivery_delay: None,
                peer_review: None,
                message_id: message_id.clone(),
                sender_id: sender_id.clone(),
                sender_session_id: None,
                cli_origin: None,
                recipient_id: watcher_id.clone(),
                kind: tau_proto::AgentMessageKind::WatchLifecycle,
                watch_provider_status: None,
                watch_work_status: None,
                watch_long_wait: None,
                watch_lifecycle: Some(tau_proto::AgentWatchLifecycleNotification {
                    state: tau_proto::AgentWatchLifecycleState::Stopped,
                    reason,
                }),
                sender_notice: None,
                recipient_notice: None,
                message: tau_proto::ContextMessage::default(),
            });
            let watcher_cid = self
                .agent_runtime
                .agent_registry
                .agent_routes
                .get(watcher_id.as_str())
                .cloned()
                .expect("live watcher route checked while installing retirement barrier");
            let sync = ConversationHeadSync {
                tool_runtime_reminder: None,
                user_response_baseline: None,
                cid: watcher_cid,
                agent_id: Some(watcher_id.clone()),
                session_generation: self.session_runtime.current_session_generation,
                fold_parent: None,
                suppress_activation_dispatch: false,
                continuation: Some(PostCommitContinuation::WatchRetirement(
                    WatchRetirementCompletion {
                        watched_agent_id: sender_id.clone(),
                        watcher_id,
                        message_id,
                    },
                )),
                notify_watchers: false,
            };
            self.enqueue_publish(
                Some(crate::harness::harness_connection_id()),
                event,
                true,
                true,
                Some(sync),
            );
        }
    }

    /// Mark one lifecycle append terminal and prune after the full barrier.
    pub(crate) fn finish_watch_retirement_delivery(
        &mut self,
        completion: &WatchRetirementCompletion,
        committed: bool,
    ) {
        let watched_agent_id = completion.watched_agent_id.to_string();
        let Some(retirement) = self
            .agent_runtime
            .agent_watch
            .pending_retirements
            .get_mut(&watched_agent_id)
        else {
            return;
        };
        let Some(delivery) = retirement.deliveries.get_mut(&completion.message_id) else {
            return;
        };
        if delivery.watcher_id != completion.watcher_id
            || delivery.outcome != WatchRetirementDeliveryOutcome::Pending
        {
            return;
        }
        delivery.outcome = if committed {
            WatchRetirementDeliveryOutcome::Committed
        } else {
            WatchRetirementDeliveryOutcome::Failed
        };
        if !committed {
            tracing::error!(
                target: "tau_harness::agent_lifecycle",
                watched_agent_id,
                watcher_id = %completion.watcher_id,
                message_id = %completion.message_id,
                reason = "watch_lifecycle_append_failed",
                action = "prune_after_barrier",
                "watched-agent lifecycle delivery failed"
            );
        }
        if retirement
            .deliveries
            .values()
            .any(|delivery| delivery.outcome == WatchRetirementDeliveryOutcome::Pending)
        {
            return;
        }
        self.agent_runtime
            .agent_watch
            .pending_retirements
            .remove(&watched_agent_id);
        self.prune_agent_watch_endpoint(&watched_agent_id);
    }

    fn prune_agent_watch_endpoint(&mut self, agent_id: &str) {
        self.agent_runtime
            .agent_watch
            .pending_long_wait_notifications
            .retain_mut(|batch| {
                if batch.sender_id == agent_id {
                    return false;
                }
                batch.retain_recipients(|(watcher_id, _)| watcher_id != agent_id)
            });
        let outgoing = self
            .agent_runtime
            .agent_watch
            .forward
            .remove(agent_id)
            .unwrap_or_default();
        let incoming = self
            .agent_runtime
            .agent_watch
            .reverse
            .remove(agent_id)
            .unwrap_or_default();

        for watched_agent_id in outgoing {
            if let Some(watchers) = self
                .agent_runtime
                .agent_watch
                .reverse
                .get_mut(&watched_agent_id)
            {
                watchers.remove(agent_id);
                if watchers.is_empty() {
                    self.agent_runtime
                        .agent_watch
                        .reverse
                        .remove(&watched_agent_id);
                }
            }
            self.retire_agent_watch_subscription(agent_id, &watched_agent_id);
        }

        for watcher_id in incoming {
            if let Some(watched) = self.agent_runtime.agent_watch.forward.get_mut(&watcher_id) {
                watched.remove(agent_id);
                if watched.is_empty() {
                    self.agent_runtime.agent_watch.forward.remove(&watcher_id);
                }
            }
            self.retire_agent_watch_subscription(&watcher_id, agent_id);
            if self.agent_message_recipient_status(&watcher_id) == AgentMessageRecipientStatus::Live
            {
                self.publish_agent_watches_snapshot(
                    &watcher_id,
                    Some(agent_id),
                    AgentWatchUpdateCause::WatcherPruned,
                );
            }
        }

        self.agent_runtime
            .agent_watch
            .provider_status
            .remove(agent_id);
    }

    /// Remove one subscription identity and all delivery-dedupe state it owns.
    fn retire_agent_watch_subscription(&mut self, watcher_id: &str, watched_agent_id: &str) {
        if let Some(subscription_id) = self
            .agent_runtime
            .agent_watch
            .subscriptions
            .remove(&(watcher_id.to_owned(), watched_agent_id.to_owned()))
        {
            self.agent_runtime
                .agent_watch
                .pending_long_wait_notifications
                .retain_mut(|batch| {
                    batch.retain_recipients(|(_, candidate)| candidate != &subscription_id)
                });
            self.agent_runtime
                .agent_watch
                .provider_deliveries
                .remove(&subscription_id);
        }
    }

    fn publish_agent_watches_snapshot(
        &mut self,
        watcher_id: &str,
        changed_agent_id: Option<&str>,
        cause: AgentWatchUpdateCause,
    ) {
        let watched_agent_ids = self
            .agent_runtime
            .agent_watch
            .forward
            .get(watcher_id)
            .map(|watched| {
                watched
                    .iter()
                    .map(crate::parse_agent_id)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        self.publish_event(
            Some(crate::harness::harness_connection_id()),
            Event::AgentWatchesUpdated(AgentWatchesUpdated {
                session_id: self.session_runtime.current_session_id.clone(),
                watcher_id: crate::parse_agent_id(watcher_id),
                watched_agent_ids,
                changed_agent_id: changed_agent_id.map(crate::parse_agent_id),
                cause,
            }),
        );
    }

    /// Apply one canonical report and fan out its typed live transition.
    pub(crate) fn report_agent_work_status(
        &mut self,
        conversation_id: &AgentId,
        report: crate::WorkStatusReport,
    ) -> Result<bool, String> {
        let now = Instant::now();
        self.synchronize_work_waits_at(now);
        let wait_installed = self
            .installed_notification_wait_kind(conversation_id)
            .is_some();
        let (changed, watched_agent_id) = {
            let Some(agent) = self
                .agent_runtime
                .agent_registry
                .agents
                .get_mut(conversation_id)
            else {
                return Err("status caller is no longer loaded".to_owned());
            };
            let current = &mut agent.turn.work_status;
            if !current.report_in_turn_at(
                report,
                agent.turn.outer_turn.active_id(),
                now,
                wait_installed,
            ) {
                return Ok(false);
            }
            (true, agent.identity.agent_id.clone())
        };
        if let Some(watched_agent_id) = watched_agent_id {
            for watcher_id in self.watchers_for_agent(&watched_agent_id) {
                self.notify_agent_watcher_work_status(&watcher_id, &watched_agent_id, false);
            }
        }
        self.emit_agent_stats_updated(conversation_id);
        Ok(changed)
    }

    /// Deliver one typed current or live work-status projection.
    pub(crate) fn notify_agent_watcher_work_status(
        &mut self,
        watcher_id: &str,
        watched_agent_id: &str,
        initial: bool,
    ) {
        if self.agent_message_recipient_status(watcher_id) != AgentMessageRecipientStatus::Live {
            return;
        }
        let Some(subscription_id) = self
            .agent_runtime
            .agent_watch
            .subscriptions
            .get(&(watcher_id.to_owned(), watched_agent_id.to_owned()))
            .cloned()
        else {
            return;
        };
        let status = self
            .agent_runtime
            .agent_registry
            .agent_routes
            .get(watched_agent_id)
            .and_then(|cid| self.agent_runtime.agent_registry.agents.get(cid))
            .map(|agent| agent.turn.work_status.clone())
            .unwrap_or_default();
        let sender_id = crate::parse_agent_id(watched_agent_id);
        self.publish_event(
            Some(crate::harness::harness_connection_id()),
            Event::AgentMessageReceived(AgentMessageReceived {
                delivery_delay: None,
                peer_review: None,
                message_id: next_agent_message_id(&sender_id),
                sender_id,
                sender_session_id: None,
                cli_origin: None,
                recipient_id: crate::parse_agent_id(watcher_id),
                kind: tau_proto::AgentMessageKind::WatchWorkStatus,
                watch_provider_status: None,
                watch_work_status: Some(tau_proto::AgentWatchWorkStatusNotification {
                    session_id: self.session_runtime.current_session_id.clone(),
                    subscription_id,
                    status_epoch: status.epoch(),
                    work_status: tau_proto::WorkStatusSnapshot::new(
                        status.phase(),
                        status.title().map(ToOwned::to_owned),
                    )
                    .expect("runtime work status is canonical"),
                    initial,
                }),
                watch_long_wait: None,
                watch_lifecycle: None,
                sender_notice: None,
                recipient_notice: None,
                message: tau_proto::ContextMessage::default(),
            }),
        );
    }

    /// Materialize one captured long-wait occurrence for one subscription.
    fn notify_agent_watcher_about_long_wait(
        &mut self,
        watched_agent_id: &str,
        watcher_id: &str,
        subscription_id: String,
        status_epoch: tau_proto::AgentWorkStatusEpoch,
        threshold_minutes: u32,
    ) {
        if self.agent_message_recipient_status(watcher_id) != AgentMessageRecipientStatus::Live {
            return;
        }
        let sender_id = crate::parse_agent_id(watched_agent_id);
        self.publish_event(
            Some(crate::harness::harness_connection_id()),
            Event::AgentMessageReceived(AgentMessageReceived {
                delivery_delay: None,
                peer_review: None,
                message_id: next_agent_message_id(&sender_id),
                sender_id,
                sender_session_id: None,
                cli_origin: None,
                recipient_id: crate::parse_agent_id(watcher_id),
                kind: tau_proto::AgentMessageKind::WatchLongWait,
                watch_provider_status: None,
                watch_work_status: None,
                watch_long_wait: Some(tau_proto::AgentWatchLongWaitNotification {
                    session_id: self.session_runtime.current_session_id.clone(),
                    subscription_id,
                    status_epoch,
                    threshold_minutes,
                }),
                watch_lifecycle: None,
                sender_notice: None,
                recipient_notice: None,
                message: tau_proto::ContextMessage::default(),
            }),
        );
    }

    /// Record and fan out a sanitized provider snapshot, hard-deduplicated per
    /// subscription, turn, prompt, phase, and category.
    pub(crate) fn update_agent_watch_provider_status(
        &mut self,
        watched_agent_id: &str,
        mut status: tau_proto::AgentWatchProviderStatusNotification,
    ) {
        if self.agent_message_recipient_status(watched_agent_id)
            != AgentMessageRecipientStatus::Live
        {
            return;
        }
        status.initial = false;
        if self
            .agent_runtime
            .agent_watch
            .provider_status
            .get(watched_agent_id)
            .is_some_and(|current| provider_status_update_is_stale(current, &status))
        {
            return;
        }
        self.agent_runtime
            .agent_watch
            .provider_status
            .insert(watched_agent_id.to_owned(), status.clone());
        for watcher_id in self.watchers_for_agent(watched_agent_id) {
            self.notify_agent_watcher_provider_status(
                &watcher_id,
                watched_agent_id,
                &status,
                false,
            );
        }
    }

    /// Project harness-owned durable recovery state into the current sanitized
    /// watcher snapshot.
    pub(crate) fn project_agent_watch_provider_state(
        &mut self,
        cid: &crate::AgentId,
        agent_prompt_id: tau_proto::AgentPromptId,
        state: tau_proto::AgentWatchProviderState,
    ) {
        let Some(watched_agent_id) = self.ensure_agent_id_for_agent(cid) else {
            return;
        };
        let turn_generation = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .map_or(tau_proto::AgentOuterTurnGeneration::initial(), |agent| {
                agent.turn.turn_generation
            });
        self.update_agent_watch_provider_status(
            &watched_agent_id,
            tau_proto::AgentWatchProviderStatusNotification {
                session_id: self.session_runtime.current_session_id.clone(),
                subscription_id: String::new(),
                turn_generation,
                agent_prompt_id,
                state,
                initial: false,
            },
        );
    }

    /// Return the exact rejected inference and attempt that own one durable
    /// reactive compaction transaction.
    pub(crate) fn reactive_compaction_watch_owner(
        &self,
        cid: &crate::AgentId,
        transaction_id: &tau_proto::CompactionTransactionId,
    ) -> Option<(tau_proto::AgentPromptId, u32)> {
        let agent_id = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)?
            .identity
            .agent_id
            .as_ref()?;
        let tree = self.session_runtime.agent_store.agent(agent_id.as_str())?;
        let prompt_id = tree
            .reactive_compaction_source_prompt(transaction_id)?
            .clone();
        let attempt = tree
            .provider_attempt_for_prompt(&prompt_id)
            .map(tau_proto::ProviderAttempt::get)
            .unwrap_or(1);
        Some((prompt_id, attempt))
    }

    /// Keep the existing reactive provider-watch phase correlated to the
    /// original rejected inference across retreat and rolling successors.
    pub(crate) fn project_reactive_compaction_watch_state(
        &mut self,
        cid: &crate::AgentId,
        transaction_id: &tau_proto::CompactionTransactionId,
    ) {
        let Some((agent_prompt_id, attempt)) =
            self.reactive_compaction_watch_owner(cid, transaction_id)
        else {
            return;
        };
        let already_current = self
            .ensure_agent_id_for_agent(cid)
            .and_then(|agent_id| {
                self.agent_runtime
                    .agent_watch
                    .provider_status
                    .get(agent_id.as_str())
            })
            .is_some_and(|status| {
                status.agent_prompt_id == agent_prompt_id
                    && matches!(
                        status.state,
                        tau_proto::AgentWatchProviderState::RecoveringContext {
                            attempt: current
                        } if current == attempt
                    )
            });
        if !already_current {
            self.project_agent_watch_provider_state(
                cid,
                agent_prompt_id,
                tau_proto::AgentWatchProviderState::RecoveringContext { attempt },
            );
        }
    }

    /// Retire only the reactive provider-watch phase owned by this
    /// transaction's original rejected inference.
    pub(crate) fn retire_reactive_compaction_watch_state(
        &mut self,
        cid: &crate::AgentId,
        transaction_id: &tau_proto::CompactionTransactionId,
    ) {
        let Some((agent_prompt_id, _)) = self.reactive_compaction_watch_owner(cid, transaction_id)
        else {
            return;
        };
        let Some(agent_id) = self.ensure_agent_id_for_agent(cid) else {
            return;
        };
        if self
            .agent_runtime
            .agent_watch
            .provider_status
            .get(agent_id.as_str())
            .is_some_and(|status| {
                status.agent_prompt_id == agent_prompt_id
                    && matches!(
                        status.state,
                        tau_proto::AgentWatchProviderState::RecoveringContext { .. }
                    )
            })
        {
            self.agent_runtime
                .agent_watch
                .provider_status
                .remove(agent_id.as_str());
        }
    }

    fn notify_agent_watcher_provider_status(
        &mut self,
        watcher_id: &str,
        watched_agent_id: &str,
        status: &tau_proto::AgentWatchProviderStatusNotification,
        initial: bool,
    ) {
        if self.agent_message_recipient_status(watcher_id) != AgentMessageRecipientStatus::Live
            || self.agent_message_recipient_status(watched_agent_id)
                != AgentMessageRecipientStatus::Live
        {
            return;
        }
        let Some(subscription_id) = self
            .agent_runtime
            .agent_watch
            .subscriptions
            .get(&(watcher_id.to_owned(), watched_agent_id.to_owned()))
            .cloned()
        else {
            return;
        };
        if !initial {
            let retry_notification_policy = self
                .config
                .accepted_harness_settings
                .agent_watch_retry_notification_threshold;
            if matches!(
            status.state,
            tau_proto::AgentWatchProviderState::Retrying { attempt, .. }
                if retry_notification_policy.suppresses(attempt)
            ) {
                return;
            }
            let deliveries = self
                .agent_runtime
                .agent_watch
                .provider_deliveries
                .entry(subscription_id.clone())
                .or_default();
            let decision = deliveries.record(
                status.turn_generation,
                &status.agent_prompt_id,
                path_crate_harness::AgentWatchProviderDeliveryKind::from(&status.state),
            );
            tracing::trace!(
                target: "tau_harness::agent_watch",
                subscription_id,
                turn_generation = status.turn_generation.get(),
                tracked_prompts = deliveries.prompt_count(),
                tracked_delivery_keys = deliveries.delivery_key_count(),
                should_deliver = decision.should_deliver,
                stale_generation = decision.stale_generation,
                capacity_evicted = decision.capacity_evicted,
                terminal_retired = decision.terminal_retired,
                "updated provider-status delivery dedupe cardinality"
            );
            if decision.capacity_evicted {
                tracing::debug!(
                    target: "tau_harness::agent_watch",
                    subscription_id,
                    turn_generation = status.turn_generation.get(),
                    tracked_prompts = deliveries.prompt_count(),
                    tracked_delivery_keys = deliveries.delivery_key_count(),
                    "evicted oldest provider-status prompt from delivery dedupe state"
                );
            }
            if !decision.should_deliver {
                return;
            }
        }
        let mut status = status.clone();
        status.session_id = self.session_runtime.current_session_id.clone();
        status.subscription_id = subscription_id;
        status.initial = initial;
        let sender_id = crate::parse_agent_id(watched_agent_id);
        let message = crate::prompt::watch_provider_status_text(watched_agent_id, &status);
        self.publish_event(
            Some(crate::harness::harness_connection_id()),
            Event::AgentMessageReceived(AgentMessageReceived {
                delivery_delay: None,
                peer_review: None,
                message_id: next_agent_message_id(&sender_id),
                sender_id,
                sender_session_id: None,
                cli_origin: None,
                recipient_id: crate::parse_agent_id(watcher_id),
                kind: tau_proto::AgentMessageKind::WatchProviderStatus,
                watch_provider_status: Some(status),
                watch_work_status: None,
                watch_long_wait: None,
                watch_lifecycle: None,
                sender_notice: None,
                recipient_notice: None,
                message: message.into(),
            }),
        );
    }

    pub(crate) fn publish_agent_delivery_from_agent(
        &mut self,
        agent_id: &AgentId,
        recipient_id: String,
        message: tau_proto::ContextMessage,
        kind: tau_proto::AgentMessageKind,
    ) -> Result<tau_proto::AgentMessageId, String> {
        self.publish_agent_delivery_with_advice(agent_id, recipient_id, message, kind, None)
    }

    /// Create one local message or watch occurrence with source timing advice.
    /// Receipt is captured before either projection enters publication.
    pub(crate) fn publish_agent_delivery_with_advice(
        &mut self,
        agent_id: &AgentId,
        recipient_id: String,
        message: tau_proto::ContextMessage,
        kind: tau_proto::AgentMessageKind,
        delivery_delay: Option<Duration>,
    ) -> Result<tau_proto::AgentMessageId, String> {
        let received_at = Instant::now();
        self.validate_agent_message_delivery_delay(delivery_delay, received_at)?;
        let sender_id = self
            .ensure_agent_id_for_agent(agent_id)
            .ok_or_else(|| "sender agent no longer exists".to_owned())?;
        if recipient_id == "user" {
            return Err("unsupported-message-recipient".to_owned());
        }
        match self.agent_message_recipient_status(&recipient_id) {
            AgentMessageRecipientStatus::Live => {}
            AgentMessageRecipientStatus::RestoredUnavailable => {
                return Err(format!(
                    "restored message recipient cannot resume its pre-restart delegation: \
                     `{recipient_id}`; start a replacement"
                ));
            }
            AgentMessageRecipientStatus::Stopped => {
                return Err(format!("stopped message recipient: `{recipient_id}`"));
            }
            AgentMessageRecipientStatus::Unknown => {
                return Err(format!("unknown message recipient: `{recipient_id}`"));
            }
        }
        let recipient_id = crate::parse_agent_id(&recipient_id);
        let message_id = next_agent_message_id(&sender_id);
        if kind == tau_proto::AgentMessageKind::Message {
            self.publish_for_agent_from(
                agent_id,
                Some(crate::harness::harness_connection_id()),
                Event::AgentMessageSent(AgentMessageSent {
                    review_recipient: None,
                    message_id: message_id.clone(),
                    sender_id: sender_id.clone(),
                    recipient: tau_proto::AgentMessageRecipient::Agent {
                        agent_id: recipient_id.clone(),
                    },
                    kind,
                    sender_notice: None,
                    message: message.clone(),
                }),
            );
        }
        self.publish_agent_receive_at(
            AgentMessageReceived {
                delivery_delay,
                peer_review: None,
                message_id: message_id.clone(),
                sender_id,
                sender_session_id: None,
                cli_origin: None,
                recipient_id,
                kind,
                watch_provider_status: None,
                watch_work_status: None,
                watch_long_wait: None,
                watch_lifecycle: None,
                sender_notice: None,
                recipient_notice: None,
                message,
            },
            received_at,
        );
        Ok(message_id)
    }

    /// Prepare the sender-side projection for an external message and start a
    /// worker that performs runtime-dir lookup plus socket RPC off the harness
    /// event loop. The projection is published only after confirmed delivery.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn publish_external_agent_message_from_agent(
        &mut self,
        conversation_id: &AgentId,
        recipient_session_id: tau_proto::SessionId,
        recipient: tau_proto::ExternalAgentMessageRecipient,
        message: tau_proto::ContextMessage,
        kind: tau_proto::AgentMessageKind,
        completion: Option<ExternalMessageToolCompletion>,
        delivery_delay: Option<Duration>,
    ) -> Result<(), String> {
        self.publish_external_agent_message_inner(
            conversation_id,
            recipient_session_id,
            recipient,
            message,
            kind,
            completion,
            None,
            delivery_delay,
        )
    }

    /// Dispatches only a main-approved retained outbound message, preserving
    /// its logical identity and original sender-notice snapshot.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn dispatch_reviewed_external_message(
        &mut self,
        conversation_id: &AgentId,
        recipient_session_id: tau_proto::SessionId,
        recipient: tau_proto::ExternalAgentMessageRecipient,
        message: tau_proto::ContextMessage,
        completion: Option<ExternalMessageToolCompletion>,
        message_id: tau_proto::AgentMessageId,
        sender_notice: Option<tau_proto::InterSessionNotice>,
        delivery_delay: Option<Duration>,
    ) -> Result<(), String> {
        self.publish_external_agent_message_inner(
            conversation_id,
            recipient_session_id,
            recipient,
            message,
            tau_proto::AgentMessageKind::Message,
            completion,
            Some((message_id, sender_notice)),
            delivery_delay,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn publish_external_agent_message_inner(
        &mut self,
        conversation_id: &AgentId,
        recipient_session_id: tau_proto::SessionId,
        recipient: tau_proto::ExternalAgentMessageRecipient,
        message: tau_proto::ContextMessage,
        kind: tau_proto::AgentMessageKind,
        completion: Option<ExternalMessageToolCompletion>,
        retained: Option<(
            tau_proto::AgentMessageId,
            Option<tau_proto::InterSessionNotice>,
        )>,
        delivery_delay: Option<Duration>,
    ) -> Result<(), String> {
        let received_at = Instant::now();
        self.validate_agent_message_delivery_delay(delivery_delay, received_at)?;
        let permit = PeerIoPermit::outbound()
            .ok_or_else(|| "peer message I/O is busy; retry later".to_owned())?;
        let sender_id = self
            .ensure_agent_id_for_agent(conversation_id)
            .ok_or_else(|| "sender agent no longer exists".to_owned())?;
        let recipient = if retained.is_none()
            && matches!(
                recipient,
                tau_proto::ExternalAgentMessageRecipient::BareEntrypoint
            ) {
            self.main_agent_id()
                .and_then(|main| self.session_runtime.agent_store.agent(main.as_str()))
                .and_then(|tree| tree.peer_review_bound_main(&sender_id, &recipient_session_id))
                .cloned()
                .map(tau_proto::ExternalAgentMessageRecipient::Exact)
                .unwrap_or(recipient)
        } else {
            recipient
        };
        let message_id = retained
            .as_ref()
            .map(|(id, _)| id.clone())
            .unwrap_or_else(|| next_agent_message_id(&sender_id));
        let request_id = format!("external-{message_id}");
        let capability =
            random_external_message_capability(&mut self.agent_runtime.agent_registry.id_rng);
        let publish_sent = kind == tau_proto::AgentMessageKind::Message;
        let sender_notice = retained
            .as_ref()
            .map(|(_, notice)| notice.clone())
            .unwrap_or_else(|| {
                publish_sent
                    .then(|| {
                        self.config
                            .accepted_harness_settings
                            .inter_session
                            .outgoing_notice
                            .clone()
                    })
                    .flatten()
            });
        let allowed = match &recipient {
            tau_proto::ExternalAgentMessageRecipient::Exact(remote) => {
                self.peer_review_permits(&sender_id, &recipient_session_id, remote, true)
            }
            tau_proto::ExternalAgentMessageRecipient::BareEntrypoint => false,
        };
        if retained.is_none()
            && publish_sent
            && self
                .config
                .accepted_harness_settings
                .inter_session
                .review_direct_messages
            && self.main_agent_id() != Some(&sender_id)
            && !allowed
        {
            let completion = completion
                .ok_or_else(|| "outbound review requires a live message tool".to_owned())?;
            return self.retain_outbound_review(
                sender_id,
                recipient_session_id,
                recipient,
                message_id,
                sender_notice,
                message,
                completion,
                delivery_delay,
                received_at,
            );
        }
        self.peer_messaging.pending_external_message_auth.insert(
            message_id.clone(),
            PendingExternalAgentMessageAuth {
                delivery_delay,
                capability: capability.clone(),
                sender_session_id: self.session_runtime.current_session_id.clone(),
                sender_id: sender_id.clone(),
                recipient_session_id: recipient_session_id.clone(),
                recipient: recipient.clone(),
                kind,
                sender_notice: sender_notice.clone(),
                message: message.clone(),
            },
        );
        let request = tau_proto::ExternalAgentMessageRequest {
            delivery_delay,
            request_id,
            message_id,
            capability,
            sender_session_id: self.session_runtime.current_session_id.clone(),
            sender_id,
            recipient_session_id,
            recipient,
            kind,
            sender_notice,
            message,
        };
        let tx = self.runtime_io.tx.clone();
        let inter_session_policy = self.config.accepted_harness_settings.inter_session.clone();
        let cancellation = Arc::new(path_std_sync_atomic::AtomicBool::new(false));
        self.peer_messaging
            .peer_io_cancellations
            .retain(|pending| pending.strong_count() > 0);
        self.peer_messaging
            .peer_io_cancellations
            .push(Arc::downgrade(&cancellation));
        thread::spawn(move || {
            let _permit = permit;
            let auth_message_id = request.message_id.clone();
            let (result, protocol_warning) = send_external_agent_message_request(
                request.clone(),
                &cancellation,
                &inter_session_policy,
            );
            if let Some(completion) = completion {
                let _ = tx.send(HarnessEvent::Command(
                    HarnessCommand::ExternalMessageToolCompleted(Box::new(
                        ExternalMessageToolCompletedCommand {
                            delivery_delay: request.delivery_delay,
                            _permit: Some(_permit),
                            conversation_id: completion.conversation_id,
                            session_generation: completion.session_generation,
                            call_id: completion.call_id,
                            tool_name: completion.tool_name,
                            tool_type: completion.tool_type,
                            result,
                            protocol_warning,
                            details: completion.details,
                            auth_message_id,
                            auth_capability: request.capability.clone(),
                            publish_sent,
                            sender_id: request.sender_id.clone(),
                            recipient_session_id: request.recipient_session_id.clone(),
                            kind: request.kind,
                            sender_notice: request.sender_notice.clone(),
                            message: request.message.clone(),
                        },
                    )),
                ));
            }
        });
        Ok(())
    }

    /// Authenticate a target-harness callback for a pending outbound external
    /// message.
    pub(crate) fn handle_external_agent_message_auth_request(
        &mut self,
        request: tau_proto::ExternalAgentMessageAuthRequest,
        peer_protocol_version: tau_proto::ProtocolVersion,
    ) -> tau_proto::ExternalAgentMessageAuthResult {
        let request_id = request.request_id.clone();
        let result = self.authorize_external_agent_message(request, peer_protocol_version);
        tau_proto::ExternalAgentMessageAuthResult {
            request_id,
            authorized: result.is_ok(),
            error: result.err(),
        }
    }

    fn authorize_external_agent_message(
        &self,
        request: tau_proto::ExternalAgentMessageAuthRequest,
        peer_protocol_version: tau_proto::ProtocolVersion,
    ) -> Result<(), String> {
        let Some(pending) = self
            .peer_messaging
            .pending_external_message_auth
            .get(&request.message_id)
        else {
            return Err("unknown external message capability".to_owned());
        };
        let legacy_notice_omission = peer_protocol_version < tau_proto::ProtocolVersion::new(7, 1)
            && request.sender_notice.is_none();
        if pending.capability != request.capability
            || pending.sender_session_id != request.sender_session_id
            || pending.sender_id != request.sender_id
            || pending.recipient_session_id != request.recipient_session_id
            || pending.recipient != request.recipient
            || pending.kind != request.kind
            || (!legacy_notice_omission && pending.sender_notice != request.sender_notice)
            || pending.message != request.message
            || pending.delivery_delay != request.delivery_delay
        {
            return Err("external message capability does not match request".to_owned());
        }
        if request.sender_session_id != self.session_runtime.current_session_id {
            return Err(format!(
                "sender harness is on active session `{}`, not `{}`",
                self.session_runtime.current_session_id, request.sender_session_id
            ));
        }
        Ok(())
    }

    /// Handle an external agent message RPC accepted from a socket client.
    pub(crate) fn start_external_agent_message_auth(
        &mut self,
        client_id: tau_proto::ConnectionId,
        request: tau_proto::ExternalAgentMessageRequest,
        received_at: Instant,
    ) -> Option<tau_proto::ExternalAgentMessageResult> {
        let request_id = request.request_id.clone();
        if let Err(failure) = self.validate_external_agent_message_syntax(&request) {
            return Some(external_agent_message_failure_result(request_id, failure));
        }
        if self
            .validate_agent_message_delivery_delay(request.delivery_delay, received_at)
            .is_err()
        {
            return Some(external_agent_message_failure_result(
                request_id,
                tau_proto::ExternalAgentMessageFailure::Rejected,
            ));
        }
        let Some(permit) = PeerIoPermit::inbound(client_id.clone()) else {
            return Some(external_agent_message_failure_result(
                request_id,
                tau_proto::ExternalAgentMessageFailure::Rejected,
            ));
        };
        let tx = self.runtime_io.tx.clone();
        let session_generation = self.session_runtime.current_session_generation;
        let cancellation = Arc::new(path_std_sync_atomic::AtomicBool::new(false));
        let cancellations = self
            .peer_messaging
            .inbound_peer_io_cancellations
            .entry(client_id.clone())
            .or_default();
        cancellations.retain(|pending| pending.strong_count() > 0);
        cancellations.push(Arc::downgrade(&cancellation));
        thread::spawn(move || {
            let result = authenticate_external_agent_message_sender(&request, &cancellation)
                .map_err(|_| "external message authentication failed".to_owned());
            let _ = tx.send(HarnessEvent::Command(
                HarnessCommand::ExternalMessageAuthCompleted(Box::new(
                    crate::event::ExternalMessageAuthCompletedCommand {
                        received_at,
                        _permit: Some(permit),
                        client_id,
                        session_generation,
                        request,
                        result,
                    },
                )),
            ));
        });
        None
    }

    pub(crate) fn complete_external_agent_message_auth(
        &mut self,
        client_id: tau_proto::ConnectionId,
        session_generation: SessionGeneration,
        request: tau_proto::ExternalAgentMessageRequest,
        result: Result<(), String>,
        received_at: Instant,
    ) -> Option<tau_proto::ExternalAgentMessageResult> {
        let request_id = request.request_id.clone();
        if result.is_err() {
            return Some(external_agent_message_failure_result(
                request_id,
                tau_proto::ExternalAgentMessageFailure::Rejected,
            ));
        }
        match self.queue_external_agent_message_receive(
            client_id,
            session_generation,
            request,
            received_at,
        ) {
            Ok(()) => None,
            Err(failure) => Some(external_agent_message_failure_result(request_id, failure)),
        }
    }

    fn queue_external_agent_message_receive(
        &mut self,
        client_id: tau_proto::ConnectionId,
        session_generation: SessionGeneration,
        request: tau_proto::ExternalAgentMessageRequest,
        received_at: Instant,
    ) -> Result<(), tau_proto::ExternalAgentMessageFailure> {
        self.validate_external_agent_message_target(&request)?;
        self.validate_agent_message_delivery_delay(request.delivery_delay, received_at)
            .map_err(|_| tau_proto::ExternalAgentMessageFailure::Rejected)?;
        if session_generation != self.session_runtime.current_session_generation {
            return Err(tau_proto::ExternalAgentMessageFailure::TargetSessionChanged);
        }
        if !self
            .peer_messaging
            .external_message_peers
            .contains(&client_id)
        {
            return Err(tau_proto::ExternalAgentMessageFailure::Rejected);
        }
        if self.peer_messaging.pending_external_receive_acks.len() >= MAX_INBOUND_PEER_AUTH_JOBS {
            return Err(tau_proto::ExternalAgentMessageFailure::Rejected);
        }
        let message_id = request.message_id.clone();
        if self
            .peer_messaging
            .pending_external_receive_acks
            .contains_key(&message_id)
        {
            return Err(tau_proto::ExternalAgentMessageFailure::Rejected);
        }
        let recipient_notice = (request.kind == tau_proto::AgentMessageKind::Message)
            .then(|| {
                self.config
                    .accepted_harness_settings
                    .inter_session
                    .incoming_notice
                    .clone()
            })
            .flatten();
        let admission_bytes = external_agent_message_parts_bytes(
            &request.message,
            request.sender_notice.as_ref(),
            recipient_notice.as_ref(),
        );
        let review_recipient = self.peer_review_recipient(&request);
        if review_recipient.is_some()
            && !self
                .peer_messaging
                .external_message_peer_versions
                .get(&client_id)
                .is_some_and(|version| version.major >= 16)
        {
            // Older peers cannot represent accepted-for-review and would claim
            // worker delivery. Fail before materializing main or publishing.
            return Err(tau_proto::ExternalAgentMessageFailure::Rejected);
        }
        let (recipient_id, started, rate_admitted_at) = match &request.recipient {
            tau_proto::ExternalAgentMessageRecipient::Exact(_) if review_recipient.is_some() => {
                self.resolve_peer_entrypoint_recipient(&request.message_id, admission_bytes)
                    .map_err(|error| error.failure())?
            }
            tau_proto::ExternalAgentMessageRecipient::Exact(agent_id) => {
                let admitted_at = self
                    .admit_peer_input(agent_id, admission_bytes)
                    .map_err(|_| tau_proto::ExternalAgentMessageFailure::Rejected)?;
                (agent_id.clone(), false, admitted_at)
            }
            tau_proto::ExternalAgentMessageRecipient::BareEntrypoint => self
                .resolve_peer_entrypoint_recipient(&request.message_id, admission_bytes)
                .map_err(|error| error.failure())?,
        };
        let received = AgentMessageReceived {
            delivery_delay: request.delivery_delay,
            peer_review: review_recipient.map(|intended_recipient| {
                tau_proto::PeerMessageReview::Pending { intended_recipient }
            }),
            message_id: message_id.clone(),
            sender_id: request.sender_id,
            sender_session_id: Some(request.sender_session_id),
            cli_origin: None,
            recipient_id: recipient_id.clone(),
            kind: request.kind,
            watch_provider_status: None,
            watch_work_status: None,
            watch_long_wait: None,
            watch_lifecycle: None,
            sender_notice: request.sender_notice,
            recipient_notice,
            message: request.message,
        };
        self.peer_messaging.pending_external_receive_acks.insert(
            message_id.clone(),
            crate::harness::PendingExternalReceiveAck {
                session_generation,
                recipient_id: recipient_id.clone(),
                recipient: request.recipient,
                expected_receive: received.clone(),
                canceled: false,
                started,
                rate_admitted_at,
                completion: path_crate_harness::PendingPeerReceiveCompletion::Remote {
                    client_id,
                    request_id: request.request_id,
                },
            },
        );
        self.publish_agent_receive_at(received, received_at);
        Ok(())
    }

    /// Selects only ordinary peer exact-worker input for main review, after
    /// callback authentication of the unchanged original request.
    fn peer_review_recipient(
        &self,
        request: &tau_proto::ExternalAgentMessageRequest,
    ) -> Option<AgentId> {
        if request.kind != tau_proto::AgentMessageKind::Message
            || !self
                .config
                .accepted_harness_settings
                .inter_session
                .review_direct_messages
        {
            return None;
        }
        match &request.recipient {
            tau_proto::ExternalAgentMessageRecipient::Exact(worker)
                if self.main_agent_id() != Some(worker)
                    && !self.peer_review_permits(
                        worker,
                        &request.sender_session_id,
                        &request.sender_id,
                        false,
                    ) =>
            {
                Some(worker.clone())
            }
            _ => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn handle_external_agent_message_request_without_auth_for_test(
        &mut self,
        request: tau_proto::ExternalAgentMessageRequest,
    ) -> tau_proto::ExternalAgentMessageResult {
        let request_id = request.request_id.clone();
        let result = self.receive_external_agent_message(request);
        let (recipient_id, started, review_recipient, failure) = match result {
            Ok((recipient_id, started, review_recipient)) => {
                (Some(recipient_id), started, review_recipient, None)
            }
            Err(failure) => (None, false, None, Some(failure)),
        };
        tau_proto::ExternalAgentMessageResult {
            review_recipient,
            request_id,
            failure,
            recipient_id,
            started,
        }
    }

    #[cfg(test)]
    fn receive_external_agent_message(
        &mut self,
        request: tau_proto::ExternalAgentMessageRequest,
    ) -> Result<(AgentId, bool, Option<AgentId>), tau_proto::ExternalAgentMessageFailure> {
        let received_at = Instant::now();
        self.validate_agent_message_delivery_delay(request.delivery_delay, received_at)
            .map_err(|_| tau_proto::ExternalAgentMessageFailure::Rejected)?;
        self.validate_external_agent_message_target(&request)?;
        let recipient_notice = (request.kind == tau_proto::AgentMessageKind::Message)
            .then(|| {
                self.config
                    .accepted_harness_settings
                    .inter_session
                    .incoming_notice
                    .clone()
            })
            .flatten();
        let admission_bytes = external_agent_message_parts_bytes(
            &request.message,
            request.sender_notice.as_ref(),
            recipient_notice.as_ref(),
        );
        let review_recipient = self.peer_review_recipient(&request);
        let (recipient_id, started, _rate_admitted_at) = match &request.recipient {
            tau_proto::ExternalAgentMessageRecipient::Exact(_) if review_recipient.is_some() => {
                self.resolve_peer_entrypoint_recipient(&request.message_id, admission_bytes)
                    .map_err(|error| error.failure())?
            }
            tau_proto::ExternalAgentMessageRecipient::Exact(agent_id) => {
                let admitted_at = self
                    .admit_peer_input(agent_id, admission_bytes)
                    .map_err(|_| tau_proto::ExternalAgentMessageFailure::Rejected)?;
                (agent_id.clone(), false, admitted_at)
            }
            tau_proto::ExternalAgentMessageRecipient::BareEntrypoint => self
                .resolve_peer_entrypoint_recipient(&request.message_id, admission_bytes)
                .map_err(|error| error.failure())?,
        };
        self.publish_agent_receive_at(
            AgentMessageReceived {
                delivery_delay: request.delivery_delay,
                peer_review: review_recipient.clone().map(|intended_recipient| {
                    tau_proto::PeerMessageReview::Pending { intended_recipient }
                }),
                message_id: request.message_id,
                sender_id: request.sender_id,
                sender_session_id: Some(request.sender_session_id),
                cli_origin: None,
                recipient_id: recipient_id.clone(),
                kind: request.kind,
                watch_provider_status: None,
                watch_work_status: None,
                watch_long_wait: None,
                watch_lifecycle: None,
                sender_notice: request.sender_notice,
                recipient_notice,
                message: request.message,
            },
            received_at,
        );
        Ok((recipient_id, started, review_recipient))
    }

    fn validate_external_agent_message_target(
        &self,
        request: &tau_proto::ExternalAgentMessageRequest,
    ) -> Result<(), tau_proto::ExternalAgentMessageFailure> {
        if request.recipient_session_id != self.session_runtime.current_session_id {
            return Err(tau_proto::ExternalAgentMessageFailure::TargetSessionChanged);
        }
        if request.message.body().trim().is_empty() {
            return Err(tau_proto::ExternalAgentMessageFailure::Rejected);
        }
        let tau_proto::ExternalAgentMessageRecipient::Exact(recipient_id) = &request.recipient
        else {
            return self
                .has_peer_entrypoint()
                .then_some(())
                .ok_or(tau_proto::ExternalAgentMessageFailure::NoInterSessionReceiver);
        };
        if self.main_agent_id() == Some(recipient_id) && !self.main_agent_is_eligible(recipient_id)
        {
            return Err(tau_proto::ExternalAgentMessageFailure::RecipientRestoredUnavailable);
        }
        match self.agent_message_recipient_status(recipient_id.as_str()) {
            AgentMessageRecipientStatus::Live => {}
            AgentMessageRecipientStatus::RestoredUnavailable => {
                return Err(tau_proto::ExternalAgentMessageFailure::RecipientRestoredUnavailable);
            }
            AgentMessageRecipientStatus::Stopped => {
                return Err(tau_proto::ExternalAgentMessageFailure::RecipientStopped);
            }
            AgentMessageRecipientStatus::Unknown => {
                return Err(tau_proto::ExternalAgentMessageFailure::RecipientUnknown);
            }
        }
        Ok(())
    }

    fn validate_external_agent_message_syntax(
        &self,
        request: &tau_proto::ExternalAgentMessageRequest,
    ) -> Result<(), tau_proto::ExternalAgentMessageFailure> {
        if request.recipient_session_id != self.session_runtime.current_session_id {
            return Err(tau_proto::ExternalAgentMessageFailure::TargetSessionChanged);
        }
        if request.message.body().trim().is_empty() {
            return Err(tau_proto::ExternalAgentMessageFailure::Rejected);
        }
        if request.message.content_bytes() > MAX_EXTERNAL_AGENT_MESSAGE_BYTES {
            return Err(tau_proto::ExternalAgentMessageFailure::Rejected);
        }
        if request
            .sender_notice
            .as_ref()
            .is_some_and(|_| request.kind != tau_proto::AgentMessageKind::Message)
        {
            return Err(tau_proto::ExternalAgentMessageFailure::Rejected);
        }
        Ok(())
    }

    /// Resolve bare session demand to the canonical main, lazily creating it
    /// without inference. Matching-role workers are never candidates.
    pub(crate) fn resolve_peer_entrypoint_recipient(
        &mut self,
        _message_id: &tau_proto::AgentMessageId,
        message_bytes: usize,
    ) -> Result<(AgentId, bool, Instant), PeerEntrypointResolutionError> {
        let started = self.main_agent_id().is_none()
            && self
                .session_runtime
                .current_session_state
                .main_candidate
                .is_none();
        let recipient_id = self
            .ensure_main_agent()
            .map_err(PeerEntrypointResolutionError::Rejected)?
            .ok_or(PeerEntrypointResolutionError::NoReceiver)?;
        let admitted_at = self
            .admit_peer_input(&recipient_id, message_bytes)
            .map_err(PeerEntrypointResolutionError::Rejected)?;
        Ok((recipient_id, started, admitted_at))
    }

    /// Enforce endpoint queue, byte, and rolling-rate limits before acceptance.
    pub(crate) fn admit_peer_input(
        &mut self,
        recipient_id: &AgentId,
        message_bytes: usize,
    ) -> Result<Instant, String> {
        let loaded_wake_bytes = self
            .agent_runtime
            .agent_registry
            .agent_routes
            .get(recipient_id.as_str())
            .and_then(|cid| self.agent_runtime.agent_registry.agents.get(cid))
            .into_iter()
            .flat_map(|agent| &agent.dispatch.pending_message_wakes)
            .filter_map(|wake| wake.source.peer_admission_bytes());
        let pending_start_wake_bytes = self
            .agent_runtime
            .agent_registry
            .start_coordinator
            .operations
            .values()
            .find(|operation| {
                operation.phase != StartPhase::AwaitAcceptedCommit
                    && operation.pending.agent_id == recipient_id.as_str()
            })
            .into_iter()
            .flat_map(|operation| &operation.pending.pending_agent_message_wakes)
            .filter_map(|wake| wake.source.peer_admission_bytes());
        let parked_receive_bytes = self
            .peer_messaging
            .pending_external_receive_acks
            .values()
            .filter(|pending| &pending.recipient_id == recipient_id && !pending.canceled)
            .map(|pending| external_agent_message_admission_bytes(&pending.expected_receive));
        let (queued_count, queued_bytes) = loaded_wake_bytes
            .chain(pending_start_wake_bytes)
            .chain(parked_receive_bytes)
            .fold((0usize, 0usize), |(count, bytes), message_bytes| {
                (count.saturating_add(1), bytes.saturating_add(message_bytes))
            });
        if MAX_QUEUED_PEER_INPUTS_PER_AGENT <= queued_count
            || queued_bytes.saturating_add(message_bytes) > MAX_QUEUED_PEER_BYTES_PER_AGENT
        {
            return Err("peer input queue is full; retry later".to_owned());
        }
        let now = Instant::now();
        let accepted = self
            .peer_messaging
            .peer_input_rate
            .entry(recipient_id.clone())
            .or_default();
        while accepted.front().is_some_and(|accepted_at| {
            now.saturating_duration_since(*accepted_at) >= Duration::from_secs(60)
        }) {
            accepted.pop_front();
        }
        if accepted.len() >= MAX_ACCEPTED_PEER_INPUTS_PER_MINUTE {
            return Err("peer input rate limit reached; retry later".to_owned());
        }
        accepted.push_back(now);
        Ok(now)
    }

    /// Release a rolling-rate slot for a receive rejected before commit.
    pub(crate) fn release_peer_input_rate(&mut self, recipient_id: &AgentId, admitted_at: Instant) {
        let Some(accepted) = self.peer_messaging.peer_input_rate.get_mut(recipient_id) else {
            return;
        };
        if let Some(index) = accepted
            .iter()
            .position(|timestamp| *timestamp == admitted_at)
        {
            accepted.remove(index);
        }
        if accepted.is_empty() {
            self.peer_messaging.peer_input_rate.remove(recipient_id);
        }
    }

    /// Revalidate canonical main ownership and current runtime availability.
    pub(crate) fn peer_entrypoint_recipient_is_eligible(&self, recipient_id: &AgentId) -> bool {
        self.main_agent_id() == Some(recipient_id) && self.main_agent_is_eligible(recipient_id)
    }

    #[cfg(test)]
    pub(crate) fn handle_message_tool_call(
        &mut self,
        agent_id: &AgentId,
        call: &AgentToolCall,
        visible_tool_name: ToolName,
    ) -> Result<(), HarnessError> {
        let call_id: ToolCallId = call.id.clone();
        self.ensure_harness_owned_tool_tracking(agent_id, call, &visible_tool_name);
        let result = parse_message_args(&call.arguments).and_then(|parsed| {
            self.publish_agent_message_from_agent(
                agent_id,
                parsed.recipient_id,
                parsed.message.into(),
            )
        });
        match result {
            Ok(message_id) => self.finish_harness_owned_tool_with_cbor_result(
                agent_id,
                call_id,
                visible_tool_name,
                call.tool_type,
                crate::message_committed_receipt(&message_id),
                None,
            ),
            Err(message) => self.finish_harness_owned_tool_with_error(
                agent_id,
                call_id,
                visible_tool_name,
                call.tool_type,
                message,
                Some(call.arguments.clone()),
            ),
        }
        Ok(())
    }

    /// Handle the harness-owned `wait` tool call inline.
    pub(crate) fn handle_wait_tool_call(
        &mut self,
        agent_id: &AgentId,
        call: &AgentToolCall,
        visible_tool_name: ToolName,
    ) -> Result<(), HarnessError> {
        self.handle_wait_tool_call_at(agent_id, call, visible_tool_name, Instant::now())
    }

    /// Handle the harness-owned `wait` tool call at one supplied monotonic
    /// time.
    ///
    /// Production supplies [`Instant::now`]; deterministic scheduler tests
    /// supply a fixed clock value.
    pub(crate) fn handle_wait_tool_call_at(
        &mut self,
        agent_id: &AgentId,
        call: &AgentToolCall,
        visible_tool_name: ToolName,
        now: Instant,
    ) -> Result<(), HarnessError> {
        let call_id: ToolCallId = call.id.clone();
        if let Some(call_ref) = call.call_ref {
            self.agent_runtime
                .subagents
                .tracker_mut(agent_id)
                .retain_call_ref(call_id.clone(), call_ref);
        }
        self.ensure_harness_owned_tool_tracking(agent_id, call, &visible_tool_name);
        let parsed = parse_wait_args_with_bounds(
            &call.arguments,
            self.agent_runtime
                .subagents
                .empty
                .input_wait_timeout_bounds(),
        );
        let wait_observation = call.call_ref.map(|_| tau_proto::ObservationId::random());
        let observed_mode = match &parsed {
            Ok(WaitTarget::Exact(target)) => self
                .agent_runtime
                .subagents
                .tracker(agent_id)
                .call_ref(target)
                .map_or(tau_proto::ToolWaitMode::ExactUnresolved, |target| {
                    tau_proto::ToolWaitMode::Exact { target }
                }),
            Ok(WaitTarget::ExactAll(targets)) => targets
                .iter()
                .map(|target| {
                    self.agent_runtime
                        .subagents
                        .tracker(agent_id)
                        .call_is_owned_by(target, agent_id)
                        .then(|| {
                            self.agent_runtime
                                .subagents
                                .tracker(agent_id)
                                .call_ref(target)
                        })
                        .flatten()
                })
                .collect::<Option<Vec<_>>>()
                .map_or(tau_proto::ToolWaitMode::ExactAllUnresolved, |targets| {
                    tau_proto::ToolWaitMode::ExactAll { targets }
                }),
            Ok(WaitTarget::AnyBackground) => tau_proto::ToolWaitMode::NextBackground,
            Ok(WaitTarget::AnyInput(timeout)) => tau_proto::ToolWaitMode::ActivatingInput {
                effective_timeout_minutes: u16::try_from(timeout.as_secs() / 60)
                    .unwrap_or(u16::MAX),
            },
            Err(_) => tau_proto::ToolWaitMode::InvalidArguments,
        };
        if let (Some(observation_id), Some(wait_call)) = (wait_observation, call.call_ref) {
            self.append_best_effort_observation(
                agent_id,
                observation_id,
                Event::AgentToolWaitObserved(tau_proto::AgentToolWaitObserved {
                    wait_call,
                    mode: observed_mode,
                }),
            );
        }
        let consumable_completions: HashSet<(ToolCallRef, tau_proto::ObservationId)> = match &parsed
        {
            Ok(WaitTarget::Exact(target)) => self
                .agent_runtime
                .subagents
                .tracker(agent_id)
                .completed_call_identity_if_owned(target, agent_id)
                .into_iter()
                .collect(),
            Ok(WaitTarget::ExactAll(targets)) => targets
                .iter()
                .filter_map(|target| {
                    self.agent_runtime
                        .subagents
                        .tracker(agent_id)
                        .completed_call_identity_if_owned(target, agent_id)
                })
                .collect(),
            Ok(WaitTarget::AnyBackground) => self
                .agent_runtime
                .subagents
                .tracker_mut(agent_id)
                .oldest_completed_identity_for_owner(agent_id)
                .into_iter()
                .collect(),
            Ok(WaitTarget::AnyInput(_)) | Err(_) => HashSet::new(),
        };
        let prospective_kind = match &parsed {
            Ok(WaitTarget::Exact(_) | WaitTarget::ExactAll(_)) => DeliveryDeadlineKind::WaitTool,
            Ok(WaitTarget::AnyInput(_))
                if self.queue_prompt_can_activate(agent_id, Some(&call.id)) =>
            {
                DeliveryDeadlineKind::QuiescentWaitAny
            }
            Ok(WaitTarget::AnyBackground | WaitTarget::AnyInput(_)) => {
                DeliveryDeadlineKind::WaitAny
            }
            Err(_) => self.notification_deadline_kind_for(agent_id),
        };
        let wait_can_be_preempted = match &parsed {
            Ok(WaitTarget::ExactAll(targets)) => self
                .agent_runtime
                .subagents
                .tracker(agent_id)
                .exact_all_preflight_succeeds(targets, agent_id),
            _ => true,
        };
        let complete_only = matches!(&call.arguments, CborValue::Map(entries) if entries.iter().any(
            |(key, value)| key == &CborValue::Text("complete_only".to_owned())
                && value == &CborValue::Bool(true)));
        if wait_can_be_preempted
            && self.has_pending_wait_preempting_prompt_filtered(
                agent_id,
                &consumable_completions,
                prospective_kind,
                complete_only,
            )
        {
            let activation = self.pending_wait_preempting_activation_filtered(
                agent_id,
                &consumable_completions,
                prospective_kind,
                complete_only,
            );
            let wait = WaitRequest {
                complete_only,
                call_id: call_id.clone(),
                tool_name: visible_tool_name.clone(),
                owner: agent_id.clone(),
                display_args: String::new(),
                call_ref: call.call_ref,
                wait_observation,
                registration: None,
            };
            let settlement_outcome = activation.map(|activation| match &parsed {
                Ok(WaitTarget::AnyInput(_)) => {
                    tau_proto::ToolWaitOutcome::InputAvailable { activation }
                }
                Ok(WaitTarget::Exact(target))
                    if !self
                        .agent_runtime
                        .subagents
                        .tracker(agent_id)
                        .call_is_owned_by(target, agent_id) =>
                {
                    tau_proto::ToolWaitOutcome::Rejected {
                        reason: tau_proto::WaitRejectionReason::UnknownTarget,
                    }
                }
                Ok(WaitTarget::Exact(_)) | Ok(WaitTarget::AnyBackground) => {
                    tau_proto::ToolWaitOutcome::InterruptedByActivation { activation }
                }
                Ok(WaitTarget::ExactAll(_)) => {
                    tau_proto::ToolWaitOutcome::InterruptedByActivation { activation }
                }
                Err(_) => tau_proto::ToolWaitOutcome::Rejected {
                    reason: tau_proto::WaitRejectionReason::InvalidArguments,
                },
            });
            let mut reply = match parsed {
                Ok(WaitTarget::Exact(target)) => {
                    if !self
                        .agent_runtime
                        .subagents
                        .tracker(agent_id)
                        .call_is_owned_by(&target, agent_id)
                    {
                        wait_error_reply(
                            call_id,
                            visible_tool_name,
                            format!("unknown tool call: `{target}`"),
                            None,
                        )
                    } else {
                        let source_tool_name = self
                            .agent_runtime
                            .subagents
                            .tracker(agent_id)
                            .call_tool_name(&target);
                        wait_interrupted_reply(call_id, visible_tool_name, source_tool_name)
                    }
                }
                Ok(WaitTarget::AnyBackground) => {
                    wait_interrupted_any_reply(call_id, visible_tool_name)
                }
                Ok(WaitTarget::ExactAll(targets)) => {
                    if targets.iter().all(|target| {
                        self.agent_runtime
                            .subagents
                            .tracker(agent_id)
                            .call_is_owned_by(target, agent_id)
                    }) {
                        wait_tracker::wait_interrupted_all_reply(call_id, visible_tool_name)
                    } else {
                        wait_error_reply(
                            call_id,
                            visible_tool_name,
                            "unknown tool call in `tool_call_ids`".to_owned(),
                            None,
                        )
                    }
                }
                Ok(WaitTarget::AnyInput(timeout)) => wait_input_available_reply(
                    call_id,
                    visible_tool_name,
                    wait_timeout_args(timeout),
                ),
                Err(message) => wait_error_reply(call_id, visible_tool_name, message, None),
            };
            if let Some(observation) = activation
                && matches!(
                    &settlement_outcome,
                    Some(tau_proto::ToolWaitOutcome::InterruptedByActivation { .. })
                )
            {
                reply = reply.with_activation(&self.wait_activation(agent_id, observation));
            }
            if let Some(outcome) = settlement_outcome {
                reply = reply.with_settlement(&wait, outcome);
            }
            self.publish_wait_replies(vec![reply]);
            return Ok(());
        }
        let start = self
            .agent_runtime
            .subagents
            .tracker_mut(agent_id)
            .handle_wait_invoke_at(
                agent_id,
                call_id.clone(),
                visible_tool_name,
                &call.arguments,
                now,
                wait_observation,
            );
        self.synchronize_work_waits_at(now);
        if let Some((observation_id, registration)) = start.registration.clone() {
            self.append_best_effort_observation(
                agent_id,
                observation_id,
                Event::AgentToolWaitRegistered(registration),
            );
        }
        if let Some(target) = start.suppress_call_id {
            self.suppress_background_completion_prompt(agent_id, target);
        }
        for target in start.suppress_call_ids {
            let removed_pending_notice =
                self.suppress_background_completion_prompt(agent_id, target.clone());
            self.agent_runtime
                .subagents
                .tracker_mut(agent_id)
                .record_exact_all_notice_suppressed(&call_id, &target, removed_pending_notice);
        }
        self.publish_wait_replies(start.reply.into_iter().collect());
        Ok(())
    }

    /// Prospective wait registration uses the same cause filter as live
    /// updates.
    pub(super) fn has_pending_wait_preempting_prompt_filtered(
        &self,
        agent_id: &AgentId,
        consumable_completions: &HashSet<(ToolCallRef, tau_proto::ObservationId)>,
        deadline_kind: crate::agent::DeliveryDeadlineKind,
        complete_only: bool,
    ) -> bool {
        if self
            .wait_preempting_wake(agent_id, deadline_kind, complete_only)
            .is_some()
        {
            return true;
        }
        self.agent_runtime
            .agent_registry
            .agents
            .get(agent_id)
            .is_some_and(|agent| {
                // Accepted activation wakes active waits at queue time. This
                // level-triggered guard closes queue-before-register. A
                // completion prompt is ignored only when this
                // exact/bare invocation can consume
                // that prompt's call, preserving completion arbitration without
                // hiding activating notices for other completed calls.
                agent.dispatch.pending_replay_activation
                    || agent.dispatch.pending_prompts.iter().any(|prompt| {
                        prompt.creates_inference_activation()
                            && prompt.delivery_schedule.as_ref().is_none_or(|schedule| {
                                schedule.is_ready_at(deadline_kind, Instant::now())
                            })
                            && (!prompt.is_activating_background_completion()
                                || prompt.background_completion.as_ref().is_none_or(
                                    |correlation| {
                                        correlation
                                            .source_call
                                            .zip(correlation.source_terminal)
                                            .is_none_or(|identity| {
                                                !consumable_completions.contains(&identity)
                                            })
                                    },
                                ))
                    })
            })
    }

    /// Select the first eligible identity, never an update suppressed by this
    /// wait.
    pub(super) fn pending_wait_preempting_activation_filtered(
        &self,
        agent_id: &AgentId,
        consumable_completions: &HashSet<(ToolCallRef, tau_proto::ObservationId)>,
        deadline_kind: crate::agent::DeliveryDeadlineKind,
        complete_only: bool,
    ) -> Option<tau_proto::ObservationId> {
        let agent = self.agent_runtime.agent_registry.agents.get(agent_id)?;
        self.wait_preempting_wake(agent_id, deadline_kind, complete_only)
            .and_then(|wake| wake.activation_observation)
            .or_else(|| {
                agent.dispatch.pending_prompts.iter().find_map(|prompt| {
                    (prompt.creates_inference_activation()
                        && prompt.delivery_schedule.as_ref().is_none_or(|schedule| {
                            schedule.is_ready_at(deadline_kind, Instant::now())
                        })
                        && (!prompt.is_activating_background_completion()
                            || prompt
                                .background_completion
                                .as_ref()
                                .is_none_or(|correlation| {
                                    correlation
                                        .source_call
                                        .zip(correlation.source_terminal)
                                        .is_none_or(|identity| {
                                            !consumable_completions.contains(&identity)
                                        })
                                })))
                    .then_some(prompt.activation_observation)
                    .flatten()
                })
            })
    }

    pub(crate) fn ensure_harness_owned_tool_tracking(
        &mut self,
        cid: &AgentId,
        call: &AgentToolCall,
        visible_tool_name: &ToolName,
    ) {
        if self
            .tool_routing
            .tool_runtime
            .tool_agents
            .contains_key(&call.id)
            || self
                .tool_routing
                .tool_runtime
                .peer_internal_tool_agents
                .contains_key(&call.id)
        {
            return;
        }
        self.tool_routing
            .tool_runtime
            .tool_agents
            .insert(call.id.clone(), cid.clone());
        let cancellable = self
            .tool_routing
            .registry
            .resolve_provider(call.name.as_str())
            .is_some_and(|provider| {
                provider.kind == tau_core::ToolProviderKind::Internal && provider.tool.cancellable
            });
        self.tool_routing.tool_runtime.pending_tools.insert(
            call.id.clone(),
            crate::harness::PendingTool {
                cancellable,
                name: visible_tool_name.clone(),
                internal_name: call.name.clone(),
                tool_type: call.tool_type,
                allows_provider_image: false,
                image_storage: Default::default(),
            },
        );
        self.bump_tools_started_for(cid);
    }

    pub(crate) fn finish_harness_owned_tool_with_result(
        &mut self,
        cid: &AgentId,
        call_id: ToolCallId,
        tool_name: ToolName,
        tool_type: ToolType,
        result: String,
        details: Option<CborValue>,
    ) {
        self.finish_harness_owned_tool_with_cbor_result(
            cid,
            call_id,
            tool_name,
            tool_type,
            details.unwrap_or(CborValue::Text(result)),
            None,
        );
    }

    pub(crate) fn finish_harness_owned_tool_with_cbor_result(
        &mut self,
        cid: &AgentId,
        call_id: ToolCallId,
        tool_name: ToolName,
        tool_type: ToolType,
        result: CborValue,
        display: Option<tau_proto::ToolUseState>,
    ) {
        let result = ToolResult {
            captured_output: None,
            presentation: Default::default(),
            call_id: call_id.clone(),
            tool_name,
            tool_type,
            result,
            provider_content: Vec::new(),
            kind: ToolResultKind::Final,
            display,
            originator: tau_proto::PromptOriginator::User,
        };
        let transcript_owner = self.harness_owned_terminal_transcript_owner(cid, &call_id);
        self.publish_harness_owned_terminal_tool_result(transcript_owner, None, result);
    }

    pub(crate) fn finish_harness_owned_tool_with_error(
        &mut self,
        cid: &AgentId,
        call_id: ToolCallId,
        tool_name: ToolName,
        tool_type: ToolType,
        message: String,
        details: Option<CborValue>,
    ) {
        self.finish_harness_owned_tool_with_display_error(
            cid, call_id, tool_name, tool_type, message, details, None,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn finish_harness_owned_tool_with_display_error(
        &mut self,
        cid: &AgentId,
        call_id: ToolCallId,
        tool_name: ToolName,
        tool_type: ToolType,
        message: String,
        details: Option<CborValue>,
        display: Option<tau_proto::ToolUseState>,
    ) {
        let error = ToolError {
            captured_output: None,
            presentation: Default::default(),
            call_id: call_id.clone(),
            tool_name,
            tool_type,
            message,
            details,
            display,
            originator: tau_proto::PromptOriginator::User,
        };
        let transcript_owner = self.harness_owned_terminal_transcript_owner(cid, &call_id);
        self.publish_harness_owned_terminal_tool_error(transcript_owner, None, error);
    }

    pub(crate) fn finish_prebuilt_internal_tool_result(&mut self, result: ToolResult) {
        self.finish_prebuilt_internal_tool_result_with_mode(
            result,
            BackgroundCompletionPromptMode::QueueAndAdvance,
        );
    }

    /// Finish an internal result while selecting its background continuation
    /// policy.
    pub(crate) fn finish_prebuilt_internal_tool_result_with_mode(
        &mut self,
        result: ToolResult,
        completion_prompt_mode: BackgroundCompletionPromptMode,
    ) {
        let call_id = result.call_id.clone();
        let Some(owner_cid) = self
            .tool_routing
            .tool_runtime
            .tool_agents
            .get(&call_id)
            .or_else(|| {
                self.tool_routing
                    .tool_runtime
                    .peer_internal_tool_agents
                    .get(&call_id)
            })
            .cloned()
        else {
            return;
        };
        if self
            .tool_routing
            .tool_runtime
            .tool_turn
            .background_selected(&call_id)
        {
            self.handle_background_tool_result_inner(
                crate::harness::harness_connection_id(),
                result,
                completion_prompt_mode,
            );
        } else {
            let transcript_owner =
                self.harness_owned_terminal_transcript_owner(&owner_cid, &call_id);
            self.publish_terminal_tool_result(transcript_owner, None, result);
        }
    }

    pub(crate) fn finish_prebuilt_internal_tool_error(&mut self, error: ToolError) {
        self.finish_prebuilt_internal_tool_error_with_mode(
            error,
            BackgroundCompletionPromptMode::QueueAndAdvance,
        );
    }

    /// Finish an internal error while selecting its background continuation
    /// policy.
    pub(crate) fn finish_prebuilt_internal_tool_error_with_mode(
        &mut self,
        error: ToolError,
        completion_prompt_mode: BackgroundCompletionPromptMode,
    ) {
        let call_id = error.call_id.clone();
        let Some(owner_cid) = self
            .tool_routing
            .tool_runtime
            .tool_agents
            .get(&call_id)
            .or_else(|| {
                self.tool_routing
                    .tool_runtime
                    .peer_internal_tool_agents
                    .get(&call_id)
            })
            .cloned()
        else {
            return;
        };
        if self
            .tool_routing
            .tool_runtime
            .tool_turn
            .background_selected(&call_id)
        {
            self.handle_background_tool_error_inner(
                Some(crate::harness::harness_connection_id()),
                error,
                completion_prompt_mode,
                tau_proto::ToolTerminalCause::ToolError,
            );
        } else {
            let transcript_owner =
                self.harness_owned_terminal_transcript_owner(&owner_cid, &call_id);
            self.publish_terminal_tool_error(transcript_owner, None, error);
        }
    }

    fn publish_wait_replies(&mut self, replies: Vec<WaitReply>) {
        if replies.is_empty() {
            return;
        }
        for mut reply in replies {
            let wait_call_id = reply.wait_call_id.clone();
            let Some(cid) = self
                .tool_routing
                .tool_runtime
                .tool_agents
                .get(&wait_call_id)
                .or_else(|| {
                    self.tool_routing
                        .tool_runtime
                        .peer_internal_tool_agents
                        .get(&wait_call_id)
                })
                .cloned()
            else {
                continue;
            };
            if reply.settlement.as_ref().is_some_and(|settlement| {
                settlement.outcome == tau_proto::ToolWaitOutcome::TimedOut
            }) && self
                .agent_runtime
                .agent_registry
                .agents
                .get_mut(&cid)
                .is_some_and(|agent| agent.turn.work_status.record_input_wait_timeout())
            {
                reply.add_timeout_advice(
                        "Seems like you're waiting in a loop. Finish the current turn and rely on a message or trigger to wake you instead of repeatedly calling `wait`.",
                    );
            }
            for call_id in reply.unsuppress_call_ids.clone() {
                self.unsuppress_background_completion_prompt(&cid, call_id);
            }
            for notice in reply.unsuppress_notices.clone() {
                self.unsuppress_background_completion_notice(&cid, notice);
            }
            for call_id in &reply.release_suppression_call_ids {
                self.release_background_completion_prompt_suppression(&cid, call_id);
            }
            for notice in &reply.remove_pending_notices {
                self.remove_pending_background_completion_notice(
                    &cid,
                    &notice.call_id,
                    Some(notice.source_call),
                    Some(notice.source_terminal),
                );
            }
            if let Some(call_id) = reply.unsuppress_call_id.clone() {
                self.unsuppress_background_completion_prompt(&cid, call_id);
            }
            for call_id in reply.suppress_call_ids.clone() {
                self.suppress_background_completion_prompt(&cid, call_id);
            }
            if let Some(call_id) = reply.suppress_call_id.clone() {
                self.suppress_background_completion_prompt(&cid, call_id);
            }
            let transcript_owner =
                self.harness_owned_terminal_transcript_owner(&cid, &wait_call_id);
            let cause = match &reply.kind {
                WaitReplyKind::Result { .. } => tau_proto::ToolTerminalCause::Completed,
                WaitReplyKind::Error { .. } => tau_proto::ToolTerminalCause::ToolError,
            };
            let wait_terminal = transcript_owner
                .and_then(|owner| self.observe_tool_terminal(owner, &wait_call_id, cause));
            if let Some(wait_terminal) = wait_terminal
                && let Some(mut settlement) = reply.settlement
            {
                settlement.wait_terminal = Some(wait_terminal);
                self.tool_routing
                    .tool_runtime
                    .pending_wait_settlements
                    .insert(wait_call_id.clone(), settlement);
            }
            match reply.kind {
                WaitReplyKind::Result { result, display } => self
                    .publish_harness_owned_terminal_tool_result(
                        transcript_owner,
                        None,
                        ToolResult {
                            captured_output: None,
                            presentation: Default::default(),
                            call_id: reply.wait_call_id,
                            tool_name: reply.wait_tool_name,
                            tool_type: ToolType::Function,
                            result,
                            provider_content: Vec::new(),
                            kind: ToolResultKind::Final,
                            display,
                            originator: tau_proto::PromptOriginator::User,
                        },
                    ),
                WaitReplyKind::Error {
                    message,
                    details,
                    display,
                } => self.publish_harness_owned_terminal_tool_error(
                    transcript_owner,
                    None,
                    ToolError {
                        captured_output: None,
                        presentation: Default::default(),
                        call_id: reply.wait_call_id,
                        tool_name: reply.wait_tool_name,
                        tool_type: ToolType::Function,
                        message,
                        details,
                        display,
                        originator: tau_proto::PromptOriginator::User,
                    },
                ),
            }
        }
        self.retire_consumed_background_completion_targets();
    }
}

/// State needed to complete an external message tool call after async delivery.
pub(crate) struct ExternalMessageToolCompletion {
    /// Conversation that owns the tool call.
    pub(crate) conversation_id: AgentId,
    /// Session generation active when the tool call was dispatched.
    pub(crate) session_generation: SessionGeneration,
    /// Tool call id to complete.
    pub(crate) call_id: ToolCallId,
    /// Visible tool name for the result/error.
    pub(crate) tool_name: ToolName,
    /// Tool type declared on the call.
    pub(crate) tool_type: ToolType,
    /// Original arguments used as error details.
    pub(crate) details: CborValue,
}

fn random_external_message_capability(rng: &mut rand::rngs::StdRng) -> String {
    use rand::Rng as _;
    use rand::distributions::Alphanumeric;

    rng.sample_iter(Alphanumeric)
        .take(48)
        .map(char::from)
        .collect()
}

fn authenticate_external_agent_message_sender(
    request: &tau_proto::ExternalAgentMessageRequest,
    cancelled: &Arc<path_std_sync::atomic::AtomicBool>,
) -> Result<(), String> {
    let deadline = Instant::now() + EXTERNAL_AGENT_MESSAGE_AUTH_TIMEOUT;
    let harness_path =
        bounded_runtime_lookup(request.sender_session_id.as_str(), deadline, cancelled)
            .map_err(|err| format!("failed to find sender harness: {err}"))?
            .ok_or_else(|| {
                format!(
                    "no running daemon for sender session `{}`",
                    request.sender_session_id
                )
            })?;
    let socket = crate::runtime_dir::socket_path(&harness_path);
    check_peer_io_active(deadline, cancelled)?;
    let mut peer = tau_socket::SocketPeer::connect_with_io_timeout(
        &socket,
        deadline.saturating_duration_since(Instant::now()),
    )
    .map_err(|err| format!("failed to connect to sender harness: {err}"))?;
    check_peer_io_active(deadline, cancelled)?;
    peer.set_write_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|err| format!("failed to set external auth deadline: {err}"))?;
    peer.send(&tau_proto::HarnessInputMessage::Hello(tau_proto::Hello {
        declaration_inspection: false,
        build_identity: None,
        protocol_version: tau_proto::PROTOCOL_VERSION,
        client_name: tau_proto::ExtensionName::parse(
            crate::harness::EXTERNAL_AGENT_MESSAGE_CLIENT_NAME,
        )
        .map_err(|error| format!("invalid external-message client name: {error}"))?,
        client_kind: tau_proto::ClientKind::External,
        expected_session_id: Some(request.sender_session_id.clone()),
        capabilities: Default::default(),
    }))
    .map_err(|err| format!("failed to send external auth hello: {err}"))?;
    await_exact_session_acceptance(&mut peer, &request.sender_session_id, deadline, cancelled)?;
    check_peer_io_active(deadline, cancelled)?;
    peer.set_write_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|err| format!("failed to set external auth deadline: {err}"))?;
    let auth_request_id = format!("auth-{}", request.request_id);
    peer.send(&tau_proto::HarnessInputMessage::ExternalAgentMessageAuth(
        tau_proto::ExternalAgentMessageAuthRequest {
            delivery_delay: request.delivery_delay,
            request_id: auth_request_id.clone(),
            message_id: request.message_id.clone(),
            capability: request.capability.clone(),
            sender_session_id: request.sender_session_id.clone(),
            sender_id: request.sender_id.clone(),
            recipient_session_id: request.recipient_session_id.clone(),
            recipient: request.recipient.clone(),
            kind: request.kind,
            sender_notice: request.sender_notice.clone(),
            message: request.message.clone(),
        },
    ))
    .map_err(|err| format!("failed to send external auth request: {err}"))?;
    loop {
        check_peer_io_active(deadline, cancelled)?;
        let Some(timeout) = deadline.checked_duration_since(Instant::now()) else {
            return Err(format!(
                "timed out after {}s waiting for external message authentication",
                EXTERNAL_AGENT_MESSAGE_AUTH_TIMEOUT.as_secs()
            ));
        };
        match peer
            .recv_timeout(timeout.min(Duration::from_millis(100)))
            .map_err(|err| format!("failed to receive external auth result: {err}"))?
        {
            tau_socket::SocketReceive::Message {
                message: tau_proto::HarnessOutputMessage::ExternalAgentMessageAuthResult(result),
            } if result.request_id == auth_request_id => {
                if result.authorized {
                    return Ok(());
                }
                return Err(result
                    .error
                    .unwrap_or_else(|| "sender rejected external message capability".to_owned()));
            }
            tau_socket::SocketReceive::Message { .. } => continue,
            tau_socket::SocketReceive::Timeout => {
                continue;
            }
            tau_socket::SocketReceive::Closed => {
                return Err("sender harness closed before external auth result".to_owned());
            }
        }
    }
}

fn send_external_agent_message_request(
    request: tau_proto::ExternalAgentMessageRequest,
    cancelled: &Arc<path_std_sync::atomic::AtomicBool>,
    policy: &tau_config::inter_session_policy::InterSessionPolicy,
) -> (
    Result<crate::event::ExternalMessageAcceptance, ExternalMessageDeliveryError>,
    Option<String>,
) {
    let result = send_external_agent_message_request_inner(request, cancelled, policy);
    match result {
        Ok(success) => (
            Ok(crate::event::ExternalMessageAcceptance {
                recipient_id: success.recipient_id,
                review_recipient: success.review_recipient,
            }),
            success.protocol_warning,
        ),
        Err(failure) => (Err(failure.error), failure.protocol_warning),
    }
}

/// Successful target delivery plus any warning learned during admission.
struct ExternalMessageDeliverySuccess {
    /// Canonical recipient returned by the target harness.
    recipient_id: AgentId,
    /// Original exact worker when the target committed a main-review
    /// occurrence.
    review_recipient: Option<AgentId>,
    /// Best-effort major-skew warning for the caller.
    protocol_warning: Option<String>,
}

/// Failed target delivery plus any warning learned before the failure.
struct ExternalMessageDeliveryFailure {
    /// Truthful transport, schema, authentication, or target failure.
    error: ExternalMessageDeliveryError,
    /// Best-effort major-skew warning retained for the caller.
    protocol_warning: Option<String>,
}

fn external_message_delivery_failure(
    error: ExternalMessageDeliveryError,
    protocol_warning: Option<String>,
) -> ExternalMessageDeliveryFailure {
    ExternalMessageDeliveryFailure {
        error,
        protocol_warning,
    }
}

fn send_external_agent_message_request_inner(
    request: tau_proto::ExternalAgentMessageRequest,
    cancelled: &Arc<path_std_sync::atomic::AtomicBool>,
    policy: &tau_config::inter_session_policy::InterSessionPolicy,
) -> Result<ExternalMessageDeliverySuccess, ExternalMessageDeliveryFailure> {
    use crate::runtime_dir::MessageTargetLookup;

    let deadline = Instant::now() + EXTERNAL_AGENT_MESSAGE_RESULT_TIMEOUT;
    let session_id = &request.recipient_session_id;
    let lookup = bounded_permitted_message_target(session_id.as_str(), deadline, cancelled, policy)
        .map_err(|err| {
            external_message_delivery_failure(
                ExternalMessageDeliveryError::Local(err.to_string()),
                None,
            )
        })?;
    let lookup_failure = |message| {
        external_message_delivery_failure(ExternalMessageDeliveryError::Local(message), None)
    };
    let harness_target = match lookup {
        MessageTargetLookup::Found(target) => target,
        MessageTargetLookup::NotFound => {
            return Err(lookup_failure(format!("session `{session_id}` not found")));
        }
        MessageTargetLookup::Unavailable => {
            return Err(lookup_failure(format!(
                "session `{session_id}` is unavailable"
            )));
        }
    };
    let socket = crate::runtime_dir::socket_path(harness_target.harness_path());
    check_peer_io_active(deadline, cancelled).map_err(|error| {
        external_message_delivery_failure(ExternalMessageDeliveryError::Local(error), None)
    })?;
    let mut peer = tau_socket::SocketPeer::connect_with_io_timeout(
        &socket,
        deadline.saturating_duration_since(Instant::now()),
    )
    .map_err(|err| {
        external_message_delivery_failure(
            ExternalMessageDeliveryError::Local(format!(
                "failed to connect to target harness: {err}"
            )),
            None,
        )
    })?;
    check_peer_io_active(deadline, cancelled).map_err(|error| {
        external_message_delivery_failure(ExternalMessageDeliveryError::Local(error), None)
    })?;
    peer.set_write_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|err| {
            external_message_delivery_failure(
                ExternalMessageDeliveryError::Local(format!(
                    "failed to set peer send deadline: {err}"
                )),
                None,
            )
        })?;
    peer.send(&tau_proto::HarnessInputMessage::Hello(tau_proto::Hello {
        declaration_inspection: false,
        build_identity: None,
        protocol_version: tau_proto::PROTOCOL_VERSION,
        client_name: tau_proto::ExtensionName::parse(
            crate::harness::EXTERNAL_AGENT_MESSAGE_CLIENT_NAME,
        )
        .map_err(|error| {
            external_message_delivery_failure(
                ExternalMessageDeliveryError::Local(format!(
                    "invalid external-message client name: {error}"
                )),
                None,
            )
        })?,
        client_kind: tau_proto::ClientKind::External,
        expected_session_id: Some(request.recipient_session_id.clone()),
        capabilities: Default::default(),
    }))
    .map_err(|err| {
        external_message_delivery_failure(
            ExternalMessageDeliveryError::Local(format!(
                "failed to send external message hello: {err}"
            )),
            None,
        )
    })?;
    let peer_protocol_version = await_exact_session_acceptance(
        &mut peer,
        &request.recipient_session_id,
        deadline,
        cancelled,
    )
    .map_err(|error| {
        external_message_delivery_failure(ExternalMessageDeliveryError::Local(error), None)
    })?;
    let protocol_warning =
        external_message_protocol_warning(peer_protocol_version, tau_proto::PROTOCOL_VERSION);
    if !crate::runtime_dir::message_target_still_permitted(
        &harness_target,
        policy,
        deadline,
        cancelled,
    ) {
        return Err(external_message_delivery_failure(
            ExternalMessageDeliveryError::Local(format!("session `{session_id}` is unavailable")),
            protocol_warning,
        ));
    }
    check_peer_io_active(deadline, cancelled).map_err(|error| {
        external_message_delivery_failure(
            ExternalMessageDeliveryError::Local(error),
            protocol_warning.clone(),
        )
    })?;
    peer.set_write_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|err| {
            external_message_delivery_failure(
                ExternalMessageDeliveryError::Local(format!(
                    "failed to set peer send deadline: {err}"
                )),
                protocol_warning.clone(),
            )
        })?;
    peer.send(&tau_proto::HarnessInputMessage::ExternalAgentMessage(
        request.clone(),
    ))
    .map_err(|err| {
        external_message_delivery_failure(
            ExternalMessageDeliveryError::Local(format!(
                "failed to send external message request: {err}"
            )),
            protocol_warning.clone(),
        )
    })?;
    loop {
        check_peer_io_active(deadline, cancelled).map_err(|error| {
            external_message_delivery_failure(
                ExternalMessageDeliveryError::Local(error),
                protocol_warning.clone(),
            )
        })?;
        let Some(timeout) = deadline.checked_duration_since(Instant::now()) else {
            return Err(external_message_delivery_failure(
                ExternalMessageDeliveryError::Local(format!(
                    "timed out after {}s waiting for external message result",
                    EXTERNAL_AGENT_MESSAGE_RESULT_TIMEOUT.as_secs()
                )),
                protocol_warning,
            ));
        };
        match peer
            .recv_timeout(timeout.min(Duration::from_millis(100)))
            .map_err(|err| {
                external_message_delivery_failure(
                    ExternalMessageDeliveryError::Local(format!(
                        "failed to receive external message result: {err}"
                    )),
                    protocol_warning.clone(),
                )
            })? {
            tau_socket::SocketReceive::Message {
                message: tau_proto::HarnessOutputMessage::ExternalAgentMessageResult(result),
            } if result.request_id == request.request_id => {
                if let Some(failure) = result.failure {
                    return Err(external_message_delivery_failure(
                        ExternalMessageDeliveryError::Target(failure),
                        protocol_warning,
                    ));
                }
                let route_valid = match (
                    &request.recipient,
                    &result.recipient_id,
                    &result.review_recipient,
                ) {
                    (
                        tau_proto::ExternalAgentMessageRecipient::Exact(expected),
                        Some(actual),
                        None,
                    ) => expected == actual,
                    (
                        tau_proto::ExternalAgentMessageRecipient::Exact(expected),
                        Some(actual),
                        Some(worker),
                    ) => {
                        request.kind == tau_proto::AgentMessageKind::Message
                            && expected == worker
                            && actual != worker
                    }
                    (tau_proto::ExternalAgentMessageRecipient::BareEntrypoint, Some(_), None) => {
                        true
                    }
                    _ => false,
                };
                if !route_valid {
                    return Err(external_message_delivery_failure(
                        ExternalMessageDeliveryError::Local(
                            "target returned an invalid peer delivery disposition".to_owned(),
                        ),
                        protocol_warning,
                    ));
                }
                return match result.recipient_id {
                    Some(recipient_id) => Ok(ExternalMessageDeliverySuccess {
                        recipient_id,
                        review_recipient: result.review_recipient,
                        protocol_warning,
                    }),
                    None => Err(external_message_delivery_failure(
                        ExternalMessageDeliveryError::Local(
                            "target harness returned success without a resolved recipient"
                                .to_owned(),
                        ),
                        protocol_warning,
                    )),
                };
            }
            tau_socket::SocketReceive::Message { .. } => continue,
            tau_socket::SocketReceive::Timeout => {
                continue;
            }
            tau_socket::SocketReceive::Closed => {
                return Err(external_message_delivery_failure(
                    ExternalMessageDeliveryError::Local(
                        "target harness closed before external message result".to_owned(),
                    ),
                    protocol_warning,
                ));
            }
        }
    }
}

/// Returns the warning header for a target harness on another major revision.
fn external_message_protocol_warning(
    peer_version: Option<tau_proto::ProtocolVersion>,
    local_version: tau_proto::ProtocolVersion,
) -> Option<String> {
    peer_version
        .filter(|peer_version| peer_version.major != local_version.major)
        .map(|peer_version| {
            format!(
                "WARNING: target harness protocol {peer_version} is major-incompatible with local protocol {local_version}; delivery was attempted best-effort"
            )
        })
}

/// Waits for the exact-session admission acknowledgement before peer semantics.
fn await_exact_session_acceptance(
    peer: &mut tau_socket::SocketPeer,
    session_id: &tau_proto::SessionId,
    deadline: Instant,
    cancelled: &Arc<path_std_sync::atomic::AtomicBool>,
) -> Result<Option<tau_proto::ProtocolVersion>, String> {
    loop {
        check_peer_io_active(deadline, cancelled)?;
        let Some(timeout) = deadline.checked_duration_since(Instant::now()) else {
            return Err("timed out waiting for exact session admission".to_owned());
        };
        match peer
            .recv_timeout(timeout.min(Duration::from_millis(100)))
            .map_err(|error| format!("failed to receive session admission: {error}"))?
        {
            tau_socket::SocketReceive::Message {
                message: tau_proto::HarnessOutputMessage::SessionAccepted(accepted),
            } if accepted.session_id == *session_id => {
                return Ok(accepted.harness_protocol_version);
            }
            tau_socket::SocketReceive::Message {
                message: tau_proto::HarnessOutputMessage::Disconnect(disconnect),
            } => {
                return Err(disconnect
                    .reason
                    .unwrap_or_else(|| "exact session admission was rejected".to_owned()));
            }
            tau_socket::SocketReceive::Message { .. } => {
                return Err("semantic response arrived before exact session admission".to_owned());
            }
            tau_socket::SocketReceive::Timeout => {}
            tau_socket::SocketReceive::Closed => {
                return Err("harness closed before exact session admission".to_owned());
            }
        }
    }
}

fn bounded_runtime_lookup(
    session_id: &str,
    deadline: Instant,
    cancelled: &Arc<path_std_sync::atomic::AtomicBool>,
) -> Result<Option<std::path::PathBuf>, crate::runtime_dir::FindHarnessForSessionError> {
    let Some(permit) = RuntimeLookupPermit::try_acquire() else {
        return Err(
            path_crate_runtime_dir::FindHarnessForSessionError::Incomplete {
                session_id: session_id.to_owned(),
            },
        );
    };
    let (tx, rx) = path_std_sync::mpsc::sync_channel(1);
    let owned_session_id = session_id.to_owned();
    let worker_session_id = owned_session_id.clone();
    let worker_cancelled = Arc::clone(cancelled);
    std::thread::spawn(move || {
        let _permit = permit;
        let result = crate::runtime_dir::find_harness_for_message_delivery_until(
            &worker_session_id,
            deadline,
            &worker_cancelled,
        );
        let _ = tx.send(result);
    });
    loop {
        if cancelled.load(Ordering::Acquire) {
            return Err(
                path_crate_runtime_dir::FindHarnessForSessionError::Incomplete {
                    session_id: owned_session_id,
                },
            );
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err(
                path_crate_runtime_dir::FindHarnessForSessionError::Incomplete {
                    session_id: owned_session_id,
                },
            );
        };
        match rx.recv_timeout(remaining.min(Duration::from_millis(100))) {
            Ok(result) => return result,
            Err(path_std_sync_mpsc::RecvTimeoutError::Timeout) => {}
            Err(path_std_sync_mpsc::RecvTimeoutError::Disconnected) => {
                return Err(
                    path_crate_runtime_dir::FindHarnessForSessionError::Incomplete {
                        session_id: owned_session_id,
                    },
                );
            }
        }
    }
}

/// Isolates exact outbound target resolution and returns a claim/root decision
/// bound to the observed socket pathname identity.
fn bounded_permitted_message_target(
    session_id: &str,
    deadline: Instant,
    cancelled: &Arc<path_std_sync::atomic::AtomicBool>,
    policy: &tau_config::inter_session_policy::InterSessionPolicy,
) -> Result<crate::runtime_dir::MessageTargetLookup, crate::runtime_dir::FindHarnessForSessionError>
{
    let Some(permit) = RuntimeLookupPermit::try_acquire() else {
        return Err(
            path_crate_runtime_dir::FindHarnessForSessionError::Incomplete {
                session_id: session_id.to_owned(),
            },
        );
    };
    let (tx, rx) = path_std_sync::mpsc::sync_channel(1);
    let owned_session_id = session_id.to_owned();
    let worker_session_id = owned_session_id.clone();
    let worker_cancelled = Arc::clone(cancelled);
    let worker_policy = policy.clone();
    std::thread::spawn(move || {
        let _permit = permit;
        let result = crate::runtime_dir::find_permitted_message_target_until(
            &worker_session_id,
            deadline,
            &worker_cancelled,
            &worker_policy,
        );
        let _ = tx.send(result);
    });
    loop {
        if cancelled.load(Ordering::Acquire) {
            return Err(
                path_crate_runtime_dir::FindHarnessForSessionError::Incomplete {
                    session_id: owned_session_id,
                },
            );
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err(
                path_crate_runtime_dir::FindHarnessForSessionError::Incomplete {
                    session_id: owned_session_id,
                },
            );
        };
        match rx.recv_timeout(remaining.min(Duration::from_millis(100))) {
            Ok(result) => return result,
            Err(path_std_sync_mpsc::RecvTimeoutError::Timeout) => {}
            Err(path_std_sync_mpsc::RecvTimeoutError::Disconnected) => {
                return Err(
                    path_crate_runtime_dir::FindHarnessForSessionError::Incomplete {
                        session_id: owned_session_id,
                    },
                );
            }
        }
    }
}

fn check_peer_io_active(
    deadline: Instant,
    cancelled: &path_std_sync::atomic::AtomicBool,
) -> Result<(), String> {
    if cancelled.load(Ordering::Acquire) {
        return Err("peer message operation canceled".to_owned());
    }
    if Instant::now() >= deadline {
        return Err("peer message operation timed out".to_owned());
    }
    Ok(())
}

#[cfg(test)]
struct TestBuiltinTools;

#[cfg(test)]
impl crate::InternalToolHandler for TestBuiltinTools {
    fn tool_specs(&self) -> Vec<tau_proto::ToolSpec> {
        vec![
            test_tool_spec("skill", None),
            wait_tool_spec(),
            message_tool_spec(),
        ]
    }

    fn handles(&self, internal_tool_name: &ToolName) -> bool {
        matches!(
            internal_tool_name.as_str(),
            "skill" | WAIT_TOOL_NAME | MESSAGE_TOOL_NAME
        )
    }

    fn handle_event(
        &self,
        host: &mut crate::InternalToolHost<'_>,
        event: &tau_proto::Event,
    ) -> Result<(), HarnessError> {
        let tau_proto::Event::ToolStarted(started) = event else {
            return Ok(());
        };
        let Some((conversation_id, call, visible_tool_name)) = host.internal_started_call(started)
        else {
            return Ok(());
        };
        match call.name.as_str() {
            "skill" => Ok(()),
            WAIT_TOOL_NAME => {
                host.handle_wait_tool_call(&conversation_id, &call, visible_tool_name)
            }
            MESSAGE_TOOL_NAME => {
                host.handle_message_tool_call(&conversation_id, &call, visible_tool_name)
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
fn message_tool_spec() -> tau_proto::ToolSpec {
    let mut spec = test_tool_spec(MESSAGE_TOOL_NAME, Some(tau_proto::BackgroundSupport::Never));
    spec.parameters = Some(serde_json::json!({
        "type":"object",
        "required":["recipient_id","message"]
    }));
    spec
}

#[cfg(test)]
fn wait_tool_spec() -> tau_proto::ToolSpec {
    test_tool_spec(WAIT_TOOL_NAME, Some(tau_proto::BackgroundSupport::Never))
}

#[cfg(test)]
fn test_tool_spec(
    name: &str,
    background_support: Option<tau_proto::BackgroundSupport>,
) -> tau_proto::ToolSpec {
    tau_proto::ToolSpec {
        cancellable: false,
        provider_scope: None,
        name: ToolName::new(name),
        model_visible_name: None,
        description: Some(name.to_owned()),
        tool_type: ToolType::Function,
        parameters: Some(serde_json::json!({"type":"object"})),
        format: None,
        tags: Vec::new(),
        enabled_by_default: true,
        background_support,
        examples: Vec::new(),
    }
}

#[cfg(test)]
#[derive(Debug, PartialEq)]
struct MessageArgs {
    recipient_id: String,
    message: String,
}

#[cfg(test)]
fn parse_message_args(arguments: &CborValue) -> Result<MessageArgs, String> {
    let CborValue::Map(entries) = arguments else {
        return Err("arguments must be an object".to_owned());
    };
    let mut recipient_id = None;
    let mut message = None;
    for (k, v) in entries {
        let CborValue::Text(name) = k else { continue };
        match name.as_str() {
            "recipient_id" => match v {
                CborValue::Text(text) => recipient_id = Some(text.clone()),
                _ => return Err("`recipient_id` must be a string".to_owned()),
            },
            "message" => match v {
                CborValue::Text(text) => message = Some(text.clone()),
                _ => return Err("`message` must be a string".to_owned()),
            },
            _ => {}
        }
    }
    let recipient_id = recipient_id.ok_or_else(|| "`recipient_id` is required".to_owned())?;
    if recipient_id.trim().is_empty() {
        return Err("`recipient_id` must not be empty".to_owned());
    }
    let message = message.ok_or_else(|| "`message` is required".to_owned())?;
    if message.trim().is_empty() {
        return Err("`message` must not be empty".to_owned());
    }
    Ok(MessageArgs {
        recipient_id,
        message,
    })
}

#[cfg(test)]
mod tests;
