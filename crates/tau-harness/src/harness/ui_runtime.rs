//! Owns attached-client transport lifecycles plus human-UI command admission,
//! routing, and replies.
//!
//! Human UI authority remains distinct from configured extensions and peers.

use super::start_coordinator::StartPhase;
use super::ui_interaction::UiInteractionAdmission;
use super::*;
use crate::agent::OutputLengthContinuationState;
use crate::debug_log::DebugEventSensitivity;

/// Exact session binding accepted by a local UI connection's Hello handshake.
pub(super) struct UiSessionAdmission {
    /// Textual session name is not enough to survive a binding replacement.
    pub(super) session_id: tau_proto::SessionId,
    /// Process-local generation captured at successful exact-session admission.
    pub(super) generation: SessionGeneration,
}

/// Runtime-only state for attached clients and human-UI command routes.
///
/// Lifetimes intentionally differ within this owner: client writers follow
/// connection lifetime; pending commands follow their session or provider;
/// retry and action tombstones survive for
/// the process lifetime. Final shutdown resolves or invalidates session-bound
/// work field by field instead of resetting the whole state. Normal connection
/// teardown removes its writer lifecycle, while the startup-failure path may
/// explicitly close a socket writer; the lifecycle owns no join handle or drop
/// side effect. This state does not own the generic event bus.
#[derive(Default)]
pub(crate) struct UiRuntimeState {
    /// An initial UI requested main before session readiness. Retained after
    /// replay completes so startup validation does not require its unused
    /// implicit ordinary composer role.
    pub(super) initial_main_requested: bool,
    /// Pending main demands. True only when Subscribe has installed selectors
    /// and is waiting for main; even live-only selectors count.
    pub(super) main_demand_clients: HashMap<tau_proto::ConnectionId, bool>,
    /// While resolving main synchronously, defer nested replay to the caller.
    pub(super) resolving_main: Option<HashSet<tau_proto::ConnectionId>>,
    /// Existing UI Hello's exact session/generation for directed local RPCs.
    pub(super) exact_session_admissions: HashMap<tau_proto::ConnectionId, UiSessionAdmission>,
    /// Monotonic explicit navigation writes; delayed implicit writes cannot
    /// override them.
    pub(super) explicit_navigation_epoch: u64,
    /// Harness-authorized bootstrap request ids awaiting ordinary UI admission.
    pub(super) pending_bootstrap_creates: HashMap<String, String>,
    /// Private bootstrap waiting for canonical main membership to commit.
    pub(super) pending_main_bootstrap: Option<super::ui_create_agent::PendingMainBootstrap>,
    /// Explicit cause of termination, from a command, UI, or admitted tool.
    pub(crate) shutdown_cause: Option<crate::event::ShutdownCause>,
    /// Action invocations awaiting their exact provider and requester route.
    pub(super) pending_action_invocations: HashMap<ActionInvocationId, PendingActionInvocation>,
    /// Terminal action invocation ids that can never be routed again.
    pub(super) completed_action_invocations: HashSet<ActionInvocationId>,
    /// Manual retry requests awaiting their exact provider owner.
    pub(super) pending_retry_prompts: HashMap<tau_proto::RetryPromptRequestId, PendingRetryPrompt>,
    /// Process-lifetime replay guard for UI-chosen retry correlations.
    pub(super) seen_retry_prompt_requests:
        HashSet<(tau_proto::ConnectionId, tau_proto::RetryPromptRequestId)>,
    /// FIFO order that bounds the retry replay guard.
    pub(super) seen_retry_prompt_request_order:
        VecDeque<(tau_proto::ConnectionId, tau_proto::RetryPromptRequestId)>,
    /// Live-log cursors and transport lifecycles for attached clients.
    pub(crate) client_writers: HashMap<tau_proto::ConnectionId, ClientWriterLifecycle>,
    /// Semantically quarantined exact-discovery probes.
    pub(super) runtime_probe_peers: HashSet<tau_proto::ConnectionId>,
    /// Socket connections that have not completed Hello admission.
    pub(crate) pending_socket_admission: HashSet<tau_proto::ConnectionId>,
    /// The runtime loop will exit for canonical harness shutdown.
    pub(super) shutdown_requested: bool,
    /// Initial-UI launches shut down after their last participating UI leaves.
    /// Explicit detach clears this for the daemon lifetime; it is never
    /// persisted.
    pub(crate) exit_on_disconnect: bool,
    /// Prevent an auto-shutdown before the first authenticated UI attaches.
    pub(super) ever_attached: bool,
    /// UIs that received a quit disposition no longer keep the daemon alive,
    /// even while their reply writer is draining.
    pub(super) quitting_uis: HashSet<tau_proto::ConnectionId>,
}

#[derive(Clone, Debug)]
pub(super) struct PendingActionInvocation {
    pub(super) owner_name: tau_proto::ExtensionName,
    pub(super) owner_instance_id: tau_proto::ExtensionInstanceId,
    pub(super) provider_connection_id: tau_proto::ConnectionId,
    pub(super) requester_client_id: tau_proto::ConnectionId,
    pub(super) session_id: tau_proto::SessionId,
    pub(super) action_id: String,
}

#[derive(Clone, Debug)]
pub(super) struct PendingRetryPrompt {
    /// UI correlation retained only for the requester-directed result.
    pub(super) ui_request_id: tau_proto::RetryPromptRequestId,
    pub(super) provider_connection_id: tau_proto::ConnectionId,
    pub(super) requester_client_id: tau_proto::ConnectionId,
    pub(super) agent_prompt_id: AgentPromptId,
    pub(super) target_agent_id: AgentId,
    pub(super) target_label: String,
}

/// Mint a process-unique provider-stage token that cannot collide with a UI's
/// replayable correlation namespace.
pub(super) fn next_provider_retry_token() -> tau_proto::RetryPromptRequestId {
    static NEXT: path_std_sync::atomic::AtomicU64 = path_std_sync_atomic::AtomicU64::new(0);
    let value = NEXT.fetch_add(1, path_std_sync_atomic::Ordering::Relaxed);
    tau_proto::RetryPromptRequestId::parse(format!("harness-retry-{value}"))
        .expect("harness retry token is valid")
}

/// A cancellable turn may have a local target but no provider to stop.
struct UiPromptCancellation {
    /// Exact prompt accepted on input, absent for turn-only work such as tools.
    target: Option<AgentPromptId>,
    /// Existing prompt to name on the routed stop.
    routed: Option<AgentPromptId>,
}

impl UiPromptCancellation {
    fn select(
        conv: &Agent,
        retained_terminal: Option<&AgentPromptId>,
        response_continuation_pending: bool,
        parked_recall: Option<&AgentPromptId>,
    ) -> Option<Self> {
        // A reserved successor is targetable before it has a provider to stop.
        // In particular, Active may still describe a failed retry predecessor.
        let checkpoint = match &conv.dispatch.activation_dispatch {
            ActivationDispatchState::AwaitingCheckpoint {
                agent_prompt_id, ..
            } => Some(agent_prompt_id),
            _ => None,
        };
        let continuation = &conv.turn.output_length_continuation;
        let output_length = match continuation {
            OutputLengthContinuationState::Planned(plan) => Some(&plan.agent_prompt_id),
            OutputLengthContinuationState::OwnerReady(owner)
            | OutputLengthContinuationState::OwnerPending(owner)
            | OutputLengthContinuationState::Active(owner) => Some(&owner.plan.agent_prompt_id),
            _ => None,
        };
        if matches!(conv.turn.turn_state, AgentTurnState::Idle)
            && output_length.is_none()
            && !response_continuation_pending
            && parked_recall.is_none()
        {
            return None;
        }
        let routed = if checkpoint.is_some() {
            None
        } else {
            conv.dispatch
                .in_flight_prompt
                .as_ref()
                .or(output_length
                    .filter(|_| matches!(continuation, OutputLengthContinuationState::Active(_))))
                .or(retained_terminal)
        };
        let target = checkpoint
            .or(routed)
            .or(parked_recall)
            .or(output_length)
            // A reactive Start still owns the rejected inference until
            // commit. Cancel the claim locally, not the finished provider.
            .or(match &conv.dispatch.activation_dispatch {
                ActivationDispatchState::ContextRecoveryClaimPending { checkpoint, .. } => {
                    Some(&checkpoint.agent_prompt_id)
                }
                _ => None,
            });
        Some(Self {
            target: target.cloned(),
            routed: routed.cloned(),
        })
    }
}

pub(super) struct CancelTarget {
    pub(super) call_id: ToolCallId,
    pub(super) tool_name: ToolName,
    pub(super) tool_type: ToolType,
    // True when the foreground tool round was already closed by a background
    // placeholder. Such calls receive a cancel request but must never receive
    // a transcript-terminal `ToolCancelled`; cancellation is reported through
    // `ToolBackgroundError` instead.
    pub(super) backgrounded: bool,
}

impl Harness {
    pub(super) fn enqueue_attached_socket_ui_publish(
        &mut self,
        client_id: &tau_proto::ConnectionId,
        event: Event,
        persist_override: Option<bool>,
    ) {
        if self.is_attached_socket_ui(client_id) {
            let persist = persist_override.unwrap_or_else(|| event.defaults_to_persist());
            self.enqueue_publish(Some(client_id), event, persist, false, None);
        }
    }

    /// Sends a content-free denial without reading any extension counters.
    pub(super) fn deny_ui_debug_event_stats_request(
        &mut self,
        client_id: &tau_proto::ConnectionId,
    ) {
        self.send_direct_harness_notice(
            client_id,
            tau_proto::notice_kind::UI_COMMAND_ERROR,
            tau_proto::NoticeLevel::Info,
            tau_proto::NoticePurpose::Response,
            "extension event stats are only available to attached local UIs".to_owned(),
        );
    }

    pub(super) fn handle_ui_debug_event_stats_request(
        &mut self,
        client_id: &tau_proto::ConnectionId,
        request: tau_proto::UiDebugEventStatsRequest,
    ) {
        if !self.is_attached_socket_ui(client_id) {
            self.deny_ui_debug_event_stats_request(client_id);
            return;
        }
        let (kind, message) = match request.extension_name {
            Some(name) => self.extension_event_stats(&name),
            None => (
                tau_proto::notice_kind::HARNESS_NOTICE,
                self.extension_stats_overview(),
            ),
        };
        self.send_direct_harness_notice(
            client_id,
            kind,
            tau_proto::NoticeLevel::Info,
            tau_proto::NoticePurpose::Response,
            message,
        );
    }

    fn extension_event_stats(&self, name: &tau_proto::ExtensionName) -> (&'static str, String) {
        let live_matches = self
            .extensions
            .entries
            .values()
            .filter(|entry| {
                entry.name == name.as_str() && entry.state != ExtensionState::Disconnected
            })
            .collect::<Vec<_>>();
        match live_matches.as_slice() {
            [] => (
                tau_proto::notice_kind::UI_COMMAND_ERROR,
                format!("no live extension named `{name}`"),
            ),
            [entry] => {
                let stats = entry.protocol_io.cumulative_stats();
                (
                    tau_proto::notice_kind::HARNESS_NOTICE,
                    tau_client::format_protocol_io_cumulative_stats(
                        &format!("Extension `{name}` protocol I/O cumulative stats"),
                        "extension -> harness",
                        "harness -> extension",
                        "no extension frames recorded yet",
                        &stats,
                    ),
                )
            }
            _ => (
                tau_proto::notice_kind::UI_COMMAND_ERROR,
                format!(
                    "extension name `{}` matched {} live connections",
                    name,
                    live_matches.len()
                ),
            ),
        }
    }

    fn extension_stats_overview(&self) -> String {
        use std::fmt::Write as _;
        const MAX_ROWS: usize = 64;
        let mut entries: Vec<_> = self.extensions.entries.iter().collect();
        entries.sort_unstable_by_key(|(id, entry)| (&entry.name, *id));
        let mut report = format!(
            "Extension protocol I/O ({} connections; bytes/frames per connection)",
            entries.len()
        );
        for (id, entry) in entries.iter().take(MAX_ROWS).copied() {
            let state = if self.extensions.restart_budget_disabled.contains(id) {
                "retry exhausted"
            } else if self.extensions.restart_deadlines.contains_key(id) {
                "retry pending"
            } else {
                match entry.state {
                    ExtensionState::Spawning => "spawning",
                    ExtensionState::Handshaking => "handshaking",
                    ExtensionState::Ready => "ready",
                    ExtensionState::Disconnected => "disconnected",
                }
            };
            let (up, down) = entry.protocol_io.cumulative_totals();
            write!(
                report,
                "\n{} [{state}] to harness {}/{}, from harness {}/{}",
                entry.name, up.bytes, up.count, down.bytes, down.count
            )
            .expect("write to string");
        }
        if entries.len() > MAX_ROWS {
            write!(report, "\n… {} more connections", entries.len() - MAX_ROWS)
                .expect("write to string");
        }
        report
    }

    pub(super) fn send_direct_harness_notice(
        &mut self,
        client_id: &tau_proto::ConnectionId,
        kind: &str,
        level: tau_proto::NoticeLevel,
        purpose: tau_proto::NoticePurpose,
        message: String,
    ) {
        let event = Event::HarnessNotice(match purpose {
            tau_proto::NoticePurpose::Response => {
                tau_proto::HarnessNotice::response(kind, message, level)
            }
            tau_proto::NoticePurpose::Alert => {
                tau_proto::HarnessNotice::alert(kind, message, level)
            }
            tau_proto::NoticePurpose::Diagnostic => {
                tau_proto::HarnessNotice::diagnostic(kind, message, level)
            }
        });
        let frame = HarnessOutputMessage::deliver_live(tau_proto::UnixMicros::now(), event);
        let _ = self.runtime_io.bus.send_to(client_id, None, frame);
    }

    /// Sends exact live-only feedback to the UI that initiated an action.
    pub(super) fn send_ui_response(
        &mut self,
        client_id: &tau_proto::ConnectionId,
        message: impl Into<String>,
    ) {
        self.send_direct_harness_notice(
            client_id,
            tau_proto::notice_kind::HARNESS_NOTICE,
            tau_proto::NoticeLevel::Info,
            tau_proto::NoticePurpose::Response,
            message.into(),
        );
    }

    /// Sends a live-only command rejection to the UI that initiated an action.
    pub(super) fn send_ui_error_response(
        &mut self,
        client_id: &tau_proto::ConnectionId,
        message: impl Into<String>,
    ) {
        self.send_direct_harness_notice(
            client_id,
            tau_proto::notice_kind::UI_COMMAND_ERROR,
            tau_proto::NoticeLevel::Warning,
            tau_proto::NoticePurpose::Response,
            message.into(),
        );
    }

    pub(super) fn handle_ui_tree_request(
        &mut self,
        client_id: &tau_proto::ConnectionId,
        tau_proto::UiTreeRequest {
            session_id,
            target_agent_id,
        }: tau_proto::UiTreeRequest,
    ) {
        if !self.is_attached_socket_ui(client_id) {
            return;
        }
        match self.tree_request_result(&session_id, target_agent_id.as_deref()) {
            Ok(message) => self.send_ui_response(client_id, message),
            Err(message) => self.send_ui_error_response(client_id, message),
        }
    }

    /// Applies an attached UI's extension restart request and sends
    /// only requester-directed transient feedback.
    pub(super) fn handle_ui_retry_extension_request(
        &mut self,
        client_id: &tau_proto::ConnectionId,
        request: tau_proto::UiRetryExtensionRequest,
    ) {
        if !self.is_attached_socket_ui(client_id) {
            return;
        }
        let now = Instant::now();
        if request.restart_running
            && let Some(name) = &request.extension_name
            && self.restart_running_extension(name, now)
        {
            self.send_ui_response(client_id, format!("Restarting {name}."));
            return;
        }
        let retried = self.retry_exhausted_extensions(request.extension_name.as_ref(), now);
        let message = match retried.as_slice() {
            [] if request.restart_running && request.extension_name.is_some() => {
                "No matching extension eligible for restart.".to_owned()
            }
            [] => "No failed extensions to retry.".to_owned(),
            [name] => format!("Retrying {name}."),
            names => format!(
                "Retrying {}.",
                names
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        };
        self.send_ui_response(client_id, message);
    }

    pub(super) fn handle_recall_queued_prompt(&mut self, req: &tau_proto::UiRecallQueuedPrompt) {
        if req.session_id != self.session_runtime.current_session_id {
            return;
        }
        let Some(cid) = self.runtime_agent_id_for_target_agent(req.target_agent_id.as_deref())
        else {
            return;
        };
        let Some(prompt) = self
            .agent_runtime
            .agent_registry
            .agents
            .get_mut(&cid)
            .and_then(|conv| {
                let index = conv
                    .dispatch
                    .pending_prompts
                    .iter()
                    .rposition(|prompt| !prompt.is_internal())?;
                conv.dispatch.pending_prompts.remove(index)
            })
        else {
            return;
        };
        let reservation = prompt.skill_read_reservation;
        if let Some(token) = reservation {
            self.retire_prompt_reads(&cid, Some(token));
        }
        let mut sensitivity = DebugEventSensitivity::Ordinary;
        if let Some(correlation) = prompt.initial_prompt_correlation {
            if correlation.bootstrap_prompt {
                sensitivity = DebugEventSensitivity::BootstrapPrompt;
            }
            self.publish_initial_failure(
                correlation,
                tau_proto::AgentPromptFailureStage::Canceled,
                "initial prompt was recalled",
                true,
            );
        }
        self.publish_event_with_debug_sensitivity(
            None,
            Event::AgentPromptRecalled(AgentPromptRecalled {
                recall_intent: req.recall_intent,
                agent_id: self
                    .target_agent_id_for_agent(&cid)
                    .expect("agent has durable id"),
                text: prompt.recall_text.unwrap_or(prompt.text),
            }),
            sensitivity,
        );
        if reservation.is_some() {
            self.resume_discovery_fold(&cid);
            self.try_advance_queue();
        }
    }

    pub(super) fn handle_cancel_prompt(
        &mut self,
        client_id: &tau_proto::ConnectionId,
        req: &UiCancelPrompt,
    ) {
        if req.session_id != self.session_runtime.current_session_id {
            self.send_ui_error_response(client_id, "cancel request is for a stale session");
            return;
        }
        let Some(cid) = self.runtime_agent_id_for_target_agent(req.target_agent_id.as_deref())
        else {
            self.send_ui_error_response(client_id, "cancel request targets an unknown agent");
            return;
        };
        if self
            .prompt_coordination
            .provider_admission
            .retries
            .contains_key(&cid)
        {
            if self.cancel_provider_retry(&cid, req.agent_prompt_id.as_ref()) {
                self.send_ui_response(client_id, "cancelled pending retry");
            } else {
                self.send_ui_error_response(client_id, "cancel request targets a different prompt");
            }
            return;
        }
        let retained_terminal_prompt_id = self.pending_provider_terminal_prompt_id(&cid);
        let response_continuation_pending = self.has_pending_response_continuation(&cid);
        let parked_recall = self.parked_recall_prompt_id(&cid).cloned();
        if let (Some(requested), Some(parked)) = (&req.agent_prompt_id, &parked_recall)
            && requested != parked
        {
            self.send_ui_error_response(client_id, "cancel request targets a different prompt");
            return;
        }
        let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(&cid) else {
            self.send_ui_error_response(client_id, "cancel request targets an unloaded agent");
            return;
        };
        if conv.dispatch.pending_cancel.is_some() {
            self.send_ui_error_response(client_id, "cancellation is already pending");
            return;
        }
        let select = |agent: &Agent| {
            UiPromptCancellation::select(
                agent,
                retained_terminal_prompt_id.as_ref(),
                response_continuation_pending,
                parked_recall.as_ref(),
            )
        };
        let targeted = if let Some(requested) = &req.agent_prompt_id {
            let Some(selection) = select(conv) else {
                self.send_ui_error_response(client_id, "no active turn to cancel");
                return;
            };
            if selection.target.as_ref() != Some(requested) {
                self.send_ui_error_response(client_id, "cancel request targets a different prompt");
                return;
            }
            Some(selection)
        } else {
            None
        };
        self.cancel_pending_context_claim(&cid);
        let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(&cid) else {
            self.send_ui_error_response(client_id, "cancel request targets an unloaded agent");
            return;
        };
        // Untargeted cancellation follows the current turn after any
        // synchronous claim teardown. A targeted request stays bound to its
        // pre-teardown selection.
        let Some(selection) = targeted.or_else(|| select(conv)) else {
            if let Some(index) = conv
                .dispatch
                .pending_prompts
                .iter()
                .position(|p| p.skill_read_reservation.is_some())
            {
                let reserved = conv
                    .dispatch
                    .pending_prompts
                    .remove(index)
                    .expect("selected queue entry");
                self.retire_prompt_reads(&cid, reserved.skill_read_reservation);
                self.reject_removed_skill(
                    &cid,
                    index,
                    reserved,
                    tau_proto::AgentPromptFailureStage::Canceled,
                    "skill invocation was canceled",
                );
                self.send_ui_response(client_id, "cancelled pending skill invocation");
                self.resume_discovery_fold(&cid);
                self.try_advance_queue();
                return;
            }
            self.send_ui_error_response(client_id, "no active turn to cancel");
            return;
        };
        // Idle work may own a parked admission and its only wake. Retire
        // turn state only when we actually accept a turn cancellation.
        conv.dispatch.invalidate_inline_compaction();
        let prompt_id = selection.routed;
        conv.dispatch.pending_cancel = Some(PendingCancel {
            requester_client_id: client_id.clone(),
            agent_prompt_id: prompt_id.clone().or(parked_recall),
            reason: "cancelled by user".to_owned(),
        });
        let _ = conv;
        self.release_provider_attempt_for_agent(&cid);
        self.send_ui_response(client_id, "cancelling current prompt");
        self.fail_pending_initial_prompts(
            &cid,
            tau_proto::AgentPromptFailureStage::Canceled,
            "initial prompt was canceled",
        );
        let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(&cid) else {
            return;
        };
        conv.dispatch
            .pending_prompts
            .retain(PendingPrompt::is_output_length_continuation);
        self.retire_prompt_reads(&cid, None);
        self.cancel_ui_prompt_input_for_agent(&cid);

        if let Some(prompt_id) = prompt_id {
            self.publish_ui_prompt_stop(&cid, req, prompt_id);
        }
        self.apply_pending_cancel_for_agent(&cid);
        self.drain_deferred_publishes();
        self.drain_publish_idle_dispatches();
    }

    /// Keep the stop for an already routed inference intact even if the local
    /// turn terminates while the publication is parked.
    fn publish_ui_prompt_stop(
        &mut self,
        cid: &AgentId,
        req: &UiCancelPrompt,
        prompt_id: AgentPromptId,
    ) {
        let active_inference = self
            .provider_runtime
            .pending_prompts
            .contains_key(&prompt_id)
            && self
                .prompt_coordination
                .prompt_runtime
                .operations
                .get(&prompt_id)
                .is_some_and(|(operation, _)| operation.is_inference())
            && self
                .agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .is_some_and(|agent| agent.dispatch.in_flight_prompt.as_ref() == Some(&prompt_id));
        let event = Event::UiCancelPrompt(UiCancelPrompt {
            session_id: req.session_id.clone(),
            target_agent_id: self.target_agent_id_for_agent(cid),
            agent_prompt_id: Some(prompt_id),
        });
        let source = self.resolved_publish_source(None);
        let persist = event.defaults_to_persist();
        self.enqueue_publish(source.as_ref(), event, persist, active_inference, None);
    }

    pub(super) fn handle_retry_prompt(
        &mut self,
        client_id: &tau_proto::ConnectionId,
        req: tau_proto::UiRetryPrompt,
    ) {
        const RETRY_TOMBSTONE_LIMIT: usize = 1024;
        const PENDING_RETRY_LIMIT: usize = 1024;
        let reject = |this: &mut Self, target_agent_id, label: String, message: &str| {
            let _ = this.runtime_io.bus.send_to(
                client_id,
                None,
                HarnessOutputMessage::deliver(Event::UiRetryPromptResult(
                    tau_proto::UiRetryPromptResult {
                        request_id: req.request_id.clone(),
                        target_agent_id,
                        target_label: label,
                        status: None,
                        message: message.to_owned(),
                    },
                )),
            );
        };
        let request_key = (client_id.to_owned(), req.request_id.clone());
        if !self
            .ui_runtime
            .seen_retry_prompt_requests
            .insert(request_key.clone())
        {
            reject(
                self,
                req.target_agent_id,
                "selected agent".into(),
                "Cannot retry: duplicate retry request.",
            );
            return;
        }
        self.ui_runtime
            .seen_retry_prompt_request_order
            .push_back(request_key);
        while self.ui_runtime.seen_retry_prompt_request_order.len() > RETRY_TOMBSTONE_LIMIT {
            if let Some(expired) = self.ui_runtime.seen_retry_prompt_request_order.pop_front() {
                self.ui_runtime.seen_retry_prompt_requests.remove(&expired);
            }
        }
        if req.session_id != self.session_runtime.current_session_id {
            reject(
                self,
                req.target_agent_id,
                "selected agent".into(),
                "Cannot retry: the session is stale.",
            );
            return;
        }
        let Some(cid) = self.runtime_agent_id_for_target_agent(req.target_agent_id.as_deref())
        else {
            reject(
                self,
                req.target_agent_id,
                "selected agent".into(),
                "Cannot retry: no agent is selected.",
            );
            return;
        };
        let target_agent_id = self
            .target_agent_id_for_agent(&cid)
            .expect("runtime agent has durable id");
        let target_label = self
            .agent_runtime
            .agent_registry
            .agents
            .get(&cid)
            .and_then(|agent| normalize_display_name(agent.identity.display_name.as_deref()))
            .unwrap_or_else(|| target_agent_id.as_str().to_owned());
        if self
            .prompt_coordination
            .provider_admission
            .retries
            .contains_key(&cid)
        {
            let accepted = self.retry_provider_attempt_now(&cid, req.agent_prompt_id.as_ref());
            let _ = self.runtime_io.bus.send_to(
                client_id,
                None,
                HarnessOutputMessage::deliver(Event::UiRetryPromptResult(
                    tau_proto::UiRetryPromptResult {
                        request_id: req.request_id,
                        target_agent_id: Some(target_agent_id),
                        target_label,
                        status: Some(if accepted {
                            tau_proto::RetryPromptStatus::Accepted
                        } else {
                            tau_proto::RetryPromptStatus::NotParked
                        }),
                        message: if accepted {
                            "Retry admitted."
                        } else {
                            "Cannot retry: this attempt is no longer parked."
                        }
                        .to_owned(),
                    },
                )),
            );
            return;
        }
        let Some(agent_prompt_id) = self
            .agent_runtime
            .agent_registry
            .agents
            .get(&cid)
            .and_then(|agent| agent.dispatch.in_flight_prompt.clone())
        else {
            reject(
                self,
                Some(target_agent_id),
                target_label,
                "Cannot retry: the selected agent has no active prompt.",
            );
            return;
        };
        let Some(provider_connection_id) = self
            .provider_runtime
            .pending_prompts
            .get(&agent_prompt_id)
            .cloned()
        else {
            reject(
                self,
                Some(target_agent_id),
                target_label,
                "Cannot retry: the prompt's provider route is unavailable.",
            );
            return;
        };
        if self.ui_runtime.pending_retry_prompts.len() >= PENDING_RETRY_LIMIT
            || self
                .ui_runtime
                .pending_retry_prompts
                .values()
                .any(|pending| {
                    pending.requester_client_id == **client_id
                        && pending.agent_prompt_id == agent_prompt_id
                })
        {
            reject(
                self,
                Some(target_agent_id),
                target_label,
                "Cannot retry: a retry request for this prompt is already pending.",
            );
            return;
        }
        let provider_request_id = next_provider_retry_token();
        let targeted = Event::UiRetryPrompt(tau_proto::UiRetryPrompt {
            request_id: provider_request_id.clone(),
            session_id: req.session_id,
            target_agent_id: Some(target_agent_id.clone()),
            agent_prompt_id: Some(agent_prompt_id.clone()),
        });
        let delivered = self
            .runtime_io
            .bus
            .send_to(
                &provider_connection_id,
                Some(client_id),
                HarnessOutputMessage::deliver(targeted),
            )
            .is_ok_and(|report| !report.delivered_to.is_empty());
        if !delivered {
            reject(
                self,
                Some(target_agent_id),
                target_label,
                "Cannot retry: the prompt's provider route is unavailable.",
            );
            return;
        }
        if self.agent_is_ephemeral(&target_agent_id) {
            self.prompt_coordination
                .prompt_runtime
                .ephemeral_provider_retry_requests
                .insert(provider_request_id.clone());
        }
        self.ui_runtime.pending_retry_prompts.insert(
            provider_request_id,
            PendingRetryPrompt {
                ui_request_id: req.request_id,
                provider_connection_id,
                requester_client_id: client_id.clone(),
                agent_prompt_id,
                target_agent_id,
                target_label,
            },
        );
    }

    /// Marks an intercepted reactive claim for durable cancellation when its
    /// start eventually commits, without allowing remote dispatch.
    pub(super) fn cancel_pending_context_claim(&mut self, cid: &AgentId) {
        let restored_pending =
            self.agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .and_then(|agent| match &agent.dispatch.activation_dispatch {
                    path_crate_agent::ActivationDispatchState::ContextRecoveryPending {
                        checkpoint,
                    } => Some(checkpoint.clone()),
                    _ => None,
                });
        if let Some(checkpoint) = restored_pending {
            self.terminalize_replay_blocked_context_recovery(
                cid,
                &checkpoint,
                tau_proto::StandaloneCompactionFailureReason::Cancelled,
            );
            return;
        }
        let pending = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| match &agent.dispatch.activation_dispatch {
                path_crate_agent::ActivationDispatchState::ContextRecoveryClaimPending {
                    checkpoint: _,
                    transaction_id,
                } => Some((agent.identity.agent_id.clone()?, transaction_id.clone())),
                _ => None,
            });
        if let Some((agent_id, transaction_id)) = pending {
            self.prompt_coordination
                .compaction_runtime
                .suppress_start_for_cancellation(agent_id, transaction_id);
        }
    }

    /// Retry backoff has no in-flight prompt or pending UI cancel. Only a
    /// cancellation on the failed attempt's selected branch settles Working.
    pub(super) fn owns_cancelled_prompt(
        &self,
        cid: &AgentId,
        terminal: &AgentPromptTerminated,
    ) -> bool {
        let Some(agent) = self.agent_runtime.agent_registry.agents.get(cid) else {
            return false;
        };
        let prompt = &terminal.agent_prompt_id;
        if let Some(cancel) = &agent.dispatch.pending_cancel {
            return cancel.agent_prompt_id.as_ref() == Some(prompt);
        }
        if agent.dispatch.in_flight_prompt.is_some() {
            return agent.dispatch.in_flight_prompt.as_ref() == Some(prompt)
                && !self
                    .prompt_coordination
                    .prompt_runtime
                    .pending_stale_provider_responses
                    .contains_key(prompt);
        }
        let Some(tree) = self
            .session_runtime
            .agent_store
            .agent(terminal.agent_id.as_str())
        else {
            return false;
        };
        tree.selected_inference_retry_failure()
            .is_some_and(|failed| &failed.agent_prompt_id == prompt)
            && tree.prompt_started(prompt).is_some_and(|started| {
                started.outer_turn_id.as_ref() == agent.turn.outer_turn.owned_id()
            })
    }

    pub(super) fn apply_pending_cancel_for_agent(&mut self, cid: &AgentId) {
        if !self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .is_some_and(|conv| conv.dispatch.pending_cancel.is_some())
        {
            return;
        }
        self.cancel_prompt_recall(cid);
        if self.has_retained_output_length_repair(cid) {
            self.retry_pending_agent_publish_completion(cid);
            return;
        }
        let dormant_repair_exists = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| agent.identity.agent_id.as_deref())
            .and_then(|agent_id| self.session_runtime.agent_store.agent(agent_id))
            .and_then(tau_core::AgentTree::output_length_dormant_repair)
            .is_some();
        if dormant_repair_exists {
            if self.publish_chain_is_idle() {
                self.repair_dormant_output_length_lineage(cid);
            }
            return;
        }
        let Some(turn_state) = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .map(|conv| conv.turn.turn_state.clone())
        else {
            return;
        };
        match turn_state {
            AgentTurnState::Idle => {
                // Ordinary checkpoint materialization may still be Idle. Its
                // callback was detached above, so settle its exact owner here.
                if self.agent_runtime.agent_registry.agents.get(cid).is_some_and(|agent| {
                    agent.dispatch.in_flight_prompt.is_none()
                        && matches!(&agent.dispatch.activation_dispatch,
                            path_crate_agent::ActivationDispatchState::DispatchUncertain {
                                agent_prompt_id,
                                dispatch: crate::agent::InferenceDispatchOwnership { operation: tau_proto::PromptOperation::Inference, .. },
                                ..
                            } if agent.dispatch.pending_cancel.as_ref()
                                .and_then(|cancel| cancel.agent_prompt_id.as_ref()) == Some(agent_prompt_id))
                }) {
                    self.finalize_canceled_in_flight_prompt(cid);
                    return;
                }
                if self.has_pending_response_continuation(cid) {
                    let unclaimed = self
                        .agent_runtime
                        .agent_registry
                        .agents
                        .get(cid)
                        .is_some_and(|agent| {
                            matches!(
                                agent.dispatch.activation_dispatch,
                                path_crate_agent::ActivationDispatchState::None
                            )
                        });
                    if unclaimed {
                        self.runtime_io
                            .publication
                            .idle_dispatches
                            .retain(|entry| &entry.cid != cid);
                        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
                            agent.dispatch.pending_cancel = None;
                            agent.dispatch.clear_pending_prompts();
                            agent.turn.terminal_notice_eligible = false;
                        }
                        self.invalidate_working_status_after_unsuccessful_terminal(cid);
                        // Finishing the existing outer turn retires this
                        // durable source; no second source terminal is emitted.
                        self.set_agent_turn_state(cid, AgentTurnState::Idle);
                    }
                    // A write-pending checkpoint keeps cancellation until its
                    // ordinary post-commit arbitration claims the successor.
                    return;
                }
                let continuation_state = self
                    .agent_runtime
                    .agent_registry
                    .agents
                    .get(cid)
                    .map(|agent| agent.turn.output_length_continuation.clone());
                match continuation_state {
                    Some(path_crate_agent::OutputLengthContinuationState::Active(continuation))
                        if self.agent_runtime.agent_registry.agents.get(cid).is_some_and(|agent| {
                            matches!(
                                &agent.dispatch.activation_dispatch,
                                path_crate_agent::ActivationDispatchState::DispatchUncertain {
                                    agent_prompt_id, ..
                                } if *agent_prompt_id == continuation.plan.agent_prompt_id
                            )
                        }) =>
                    {
                        // Cold inference has no live thinking task, but its
                        // exact committed output-length owner still owes one
                        // typed terminal and the original outer-turn finish.
                        self.finalize_canceled_in_flight_prompt(cid);
                        return;
                    }
                    Some(path_crate_agent::OutputLengthContinuationState::OwnerReady(_)) => {
                        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
                            agent.dispatch.pending_replay_activation = true;
                        }
                        self.dispatch_activation_after_publish_idle(cid);
                        return;
                    }
                    Some(path_crate_agent::OutputLengthContinuationState::Planned(_)) => {
                        if self.publish_chain_is_idle() {
                            self.publish_output_length_steer(cid);
                        }
                        return;
                    }
                    Some(path_crate_agent::OutputLengthContinuationState::Active(_))
                        if self.agent_runtime.agent_registry.agents.get(cid).is_some_and(|agent| {
                            matches!(
                                agent.dispatch.activation_dispatch,
                                path_crate_agent::ActivationDispatchState::AwaitingCheckpoint {
                                    owner:
                                        path_crate_agent::InferenceCheckpointOwner::Standalone {
                                            ..
                                        },
                                    ..
                                }
                            )
                        }) =>
                    {
                        // A cold restart between successful compaction and its
                        // exact descendant checkpoint restores the reserved
                        // output-length owner before any provider delivery.
                        // Commit that owner first; its write-complete handler
                        // observes the pending cancellation and authors the
                        // sole canonical Cancelled terminal.
                        self.retry_standalone_inference_checkpoint(cid);
                        return;
                    }
                    Some(path_crate_agent::OutputLengthContinuationState::Active(_))
                        if self.agent_runtime.agent_registry.agents.get(cid).is_some_and(|agent| {
                            matches!(
                                agent.dispatch.activation_dispatch,
                                path_crate_agent::ActivationDispatchState::ContextRecoveryClaimPending {
                                    ..
                                }
                            )
                        }) =>
                    {
                        // The staged reactive Start owns the sole following
                        // failure. Preserve cancellation until Start
                        // write-complete can arbitrate StaleBranch to Cancelled.
                        return;
                    }
                    _ => {}
                }
                if self
                    .agent_runtime
                    .agent_registry
                    .agents
                    .get(cid)
                    .is_some_and(|agent| {
                        matches!(
                            agent.turn.output_length_continuation,
                            path_crate_agent::OutputLengthContinuationState::OwnerPending(_)
                        )
                    })
                {
                    return;
                }
                self.fail_pending_initial_prompts(
                    cid,
                    tau_proto::AgentPromptFailureStage::Canceled,
                    "initial prompt was canceled",
                );
                if let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
                    conv.dispatch.pending_cancel = None;
                    conv.dispatch.clear_pending_prompts();
                }
            }
            AgentTurnState::AgentThinking { .. } => {
                self.finalize_canceled_in_flight_prompt(cid);
                if self
                    .agent_runtime
                    .agent_registry
                    .agents
                    .get(cid)
                    .is_some_and(|agent| agent.dispatch.pending_cancel.is_some())
                {
                    return;
                }
                self.try_advance_queue();
            }
            AgentTurnState::ToolsRunning { remaining_calls } => {
                self.reject_pending_ui_compaction(cid);
                let mut cancelled_calls = remaining_calls.ordered_remaining();
                cancelled_calls.extend(
                    self.tool_routing
                        .tool_runtime
                        .tool_turn
                        .backgrounded_calls_for(cid),
                );
                cancelled_calls.sort();
                cancelled_calls.dedup();
                let foreground_pending = self.cancel_remaining_tool_calls(
                    cid,
                    cancelled_calls,
                    BackgroundCompletionPromptMode::QueuePassive,
                );
                if !foreground_pending {
                    self.finalize_cancelled_tool_turn(cid);
                }
            }
        }
    }

    pub(super) fn finalize_cancelled_tool_turn(&mut self, cid: &AgentId) {
        let requester = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| {
                agent
                    .dispatch
                    .pending_cancel
                    .as_ref()
                    .map(|pending| pending.requester_client_id.clone())
            });
        self.fail_pending_initial_prompts(
            cid,
            tau_proto::AgentPromptFailureStage::Canceled,
            "initial prompt was canceled",
        );
        if let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
            conv.dispatch.pending_cancel = None;
            conv.turn.work_status.clear_working_reminder();
            // User cancellation discards stale queued work, but keeps passive
            // background notices so the next user prompt can observe terminal
            // background cancellation events.
            conv.dispatch.pending_prompts.retain(|prompt| {
                prompt.is_passive_background_completion() || prompt.is_self_compaction_terminal()
            });
            conv.dispatch.in_flight_prompt = None;
        }
        self.invalidate_working_status_after_unsuccessful_terminal(cid);
        self.retire_prompt_reads(cid, None);
        self.set_agent_turn_state(cid, AgentTurnState::Idle);
        if let Some(requester) = requester {
            self.send_ui_response(&requester, "cancelled current turn");
        }
        if self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .is_some_and(|agent| {
                agent
                    .dispatch
                    .pending_prompts
                    .iter()
                    .any(PendingPrompt::is_self_compaction_terminal)
            })
        {
            self.fold_pending_prompts_as_steered(cid);
            self.dispatch_prompt_after_publish_idle(cid);
        }
        self.try_advance_queue();
    }

    /// Terminalizes one live cancellation and rejects its eventual late
    /// provider response.
    ///
    /// An exact output-length owner settles through its typed terminal,
    /// including cold direct and post-compaction inference. Ordinary and
    /// unstarted post-compaction inference settle on durable termination.
    pub(super) fn finalize_canceled_in_flight_prompt(&mut self, cid: &AgentId) {
        let Some((canceled_prompt_id, originator)) = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|conv| {
                // The checkpoint commit binds the cancellation to the
                // successor. Never terminalize a failed output-length
                // predecessor here.
                if matches!(
                    conv.dispatch.activation_dispatch,
                    ActivationDispatchState::AwaitingCheckpoint {
                        owner: InferenceCheckpointOwner::Inference,
                        ..
                    }
                ) {
                    return None;
                }
                conv.dispatch
                    .in_flight_prompt
                    .clone()
                    .or_else(|| match &conv.turn.output_length_continuation {
                        path_crate_agent::OutputLengthContinuationState::Active(continuation) => {
                            Some(continuation.plan.agent_prompt_id.clone())
                        }
                        _ => None,
                    })
                    .or_else(|| {
                        conv.dispatch
                            .pending_cancel
                            .as_ref()
                            .and_then(|pending| pending.agent_prompt_id.clone())
                    })
                    .map(|agent_prompt_id| (agent_prompt_id, conv.identity.originator.clone()))
            })
        else {
            return;
        };
        // Capacity recovery retries pending cancellations, but an intercepted
        // or deferred terminal still owns its original publication.
        let is_cancel = |event: &Event| {
            matches!(event, Event::AgentPromptTerminated(terminal)
            if terminal.agent_prompt_id == canceled_prompt_id
                && terminal.reason == AgentPromptTerminationReason::Canceled)
        };
        let publication = &self.runtime_io.publication;
        if publication
            .pending_intercept
            .as_ref()
            .is_some_and(|p| is_cancel(&p.event))
            || publication.deferred.iter().any(|p| is_cancel(p.event()))
        {
            return;
        }
        self.prompt_coordination
            .prompt_runtime
            .pending_materialization_timings
            .remove(&canceled_prompt_id);
        let tree = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| agent.identity.agent_id.as_deref())
            .and_then(|agent_id| self.session_runtime.agent_store.agent(agent_id));
        let durable_owner = tree.is_some_and(|tree| {
            tree.marked_inference_through(&canceled_prompt_id).is_some()
                || tree
                    .unstarted_compaction_inference_through(&canceled_prompt_id)
                    .is_some()
        });
        // Only a committed prompt start can own a terminal policy decision.
        let started = tree.is_some_and(|tree| tree.prompt_started(&canceled_prompt_id).is_some());
        self.cancel_running_compaction(cid, &canceled_prompt_id);
        let output_length_owner =
            self.agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .and_then(|agent| match &agent.turn.output_length_continuation {
                    path_crate_agent::OutputLengthContinuationState::Active(continuation)
                        if continuation.plan.agent_prompt_id == canceled_prompt_id =>
                    {
                        Some(continuation.plan.owner.clone())
                    }
                    _ => None,
                });
        if let Some(owner) = output_length_owner {
            let terminal_write_pending = self
                .runtime_io
                .publication
                .pending_intercept
                .as_ref()
                .is_some_and(|pending| {
                    matches!(
                            &pending.event,
                        Event::ProviderResponseFinished(response)
                            if response.agent_prompt_id == canceled_prompt_id
                                && matches!(
                                    response.output_length_disposition,
                                    tau_proto::OutputLengthDisposition::ContinuationTerminal { .. }
                                )
                    )
                })
                || self.runtime_io.publication.deferred.iter().any(|pending| {
                    matches!(
                        pending.event(),
                        Event::ProviderResponseFinished(response)
                            if response.agent_prompt_id == canceled_prompt_id
                                && matches!(
                                    response.output_length_disposition,
                                    tau_proto::OutputLengthDisposition::ContinuationTerminal { .. }
                                )
                    )
                })
                || self
                    .prompt_coordination
                    .prompt_runtime
                    .pending_publish_completions
                    .get(cid)
                    .is_some_and(|completion| {
                        completion.owns_output_length_terminal(&canceled_prompt_id)
                    });
            if self
                .prompt_coordination
                .prompt_runtime
                .local_route_failures
                .contains(&canceled_prompt_id)
                || terminal_write_pending
            {
                if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
                    agent.dispatch.clear_pending_prompts();
                }
                return;
            }
            let status_was_available = self
                .prompt_coordination
                .prompt_runtime
                .trailer_prompts
                .status
                .contains(&canceled_prompt_id);
            if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
                agent.turn.terminal_status_was_available = status_was_available;
                agent.turn.terminal_outer_turn_id = agent.turn.outer_turn.owned_id().cloned();
                agent.turn.terminal_notice_eligible = false;
            }
            let automatic_compaction_decision = self
                .prompt_coordination
                .prompt_runtime
                .models
                .get(&canceled_prompt_id)
                .cloned()
                .and_then(|model| {
                    let reported_input =
                        self.automatic_compaction_reported_input_tokens(cid, &model);
                    let policies = self
                        .prompt_coordination
                        .prompt_runtime
                        .compaction_policies
                        .get(&canceled_prompt_id)
                        .cloned()
                        .unwrap_or_default();
                    self.eager_automatic_compaction_decision(
                        cid,
                        model,
                        reported_input,
                        None,
                        &policies,
                    )
                });
            let response = ProviderResponseFinished {
                dispatch_to_first_semantic_us: None,
                compaction_input_bytes: None,
                error_category: None,
                automatic_compaction_decision,
                agent_prompt_id: canceled_prompt_id.clone(),
                agent_id: self
                    .target_agent_id_for_agent(cid)
                    .expect("loaded agent has durable identity"),
                output_items: Vec::new(),
                stop_reason: ProviderStopReason::Error,
                error: Some("cancelled".to_owned()),
                failure_kind: None,
                context_limit_telemetry: None,
                interrupted_retry: false,
                accepted_trailer_text: Vec::new(),
                full_tool_call_displays: Vec::new(),
                streamed_tool_items: Vec::new(),
                final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
                recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
                output_length_disposition:
                    tau_proto::OutputLengthDisposition::ContinuationTerminal {
                        outer_turn_id: owner.outer_turn_id.clone(),
                        source_agent_prompt_id: owner.source_agent_prompt_id,
                        ordinal: owner.ordinal,
                        outcome: tau_proto::OutputLengthContinuationOutcome::Cancelled,
                        outer_turn_finish_owed: true,
                    },
                originator,
                usage: None,
                estimated_api_cost_rates: None,
                estimated_api_cost_increment: None,
                compaction_original_input_tokens: None,
                compaction_output_tokens: None,
                backend: None,
                provider_attempt: Default::default(),
                provider_response_id: None,
                ws_pool_delta: None,
            };
            if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
                agent
                    .dispatch
                    .pending_prompts
                    .retain(PendingPrompt::is_output_length_continuation);
            }
            self.prompt_coordination
                .canceled_prompts
                .insert(canceled_prompt_id.clone());
            let completion = Some(AgentPublishCompletion::OutputLengthContinuation {
                cancellation: None,
                batch_parent: self
                    .selected_head_for_agent(cid)
                    .unwrap_or(tau_proto::AgentHead::Root),
                reducer: CommittedOutputLengthContinuation {
                    response: Box::new(response.clone()),
                    assistant_text: None,
                },
            });
            self.publish_finished_response_for_agent(cid, None, &response, completion, false);
            return;
        }
        if self.provider_terminal_publication_pending(cid, &canceled_prompt_id) {
            // Admission can replace a parked response with a cancellation
            // that has no tool effects, bypassing cohort registration.
            self.provider_runtime
                .cache_residency
                .discard_unattached_prompt(&canceled_prompt_id);
            if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
                agent.dispatch.clear_pending_prompts();
            }
            return;
        }
        let status_was_available = self
            .prompt_coordination
            .prompt_runtime
            .trailer_prompts
            .status
            .contains(&canceled_prompt_id);
        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
            agent.turn.terminal_status_was_available = status_was_available;
            agent.turn.terminal_outer_turn_id = agent.turn.outer_turn.owned_id().cloned();
            agent.turn.terminal_notice_eligible = false;
        }
        let cancellation_decision = self
            .prompt_coordination
            .prompt_runtime
            .models
            .get(&canceled_prompt_id)
            .filter(|_| started)
            .cloned()
            .and_then(|model| {
                let reported_input = self.automatic_compaction_reported_input_tokens(cid, &model);
                let policies = self
                    .prompt_coordination
                    .prompt_runtime
                    .compaction_policies
                    .get(&canceled_prompt_id)
                    .cloned()
                    .unwrap_or_default();
                self.eager_automatic_compaction_decision(
                    cid,
                    model,
                    reported_input,
                    None,
                    &policies,
                )
            });
        // Cancellation may already have committed a standalone outcome and
        // retired its finished provider route. This caller still owns the exact
        // runtime agent, so do not rediscover it through that obsolete route.
        self.publish_event_for_agent(
            cid,
            None,
            Event::AgentPromptTerminated(AgentPromptTerminated {
                agent_id: self.target_agent_id_for_agent(cid).expect("loaded agent"),
                agent_prompt_id: canceled_prompt_id.clone(),
                reason: AgentPromptTerminationReason::Canceled,
                originator,
                automatic_compaction_decision: cancellation_decision,
            }),
        );
        if durable_owner {
            return;
        }
        self.prompt_coordination
            .canceled_prompts
            .insert(canceled_prompt_id.clone());
        self.prompt_coordination
            .prompt_runtime
            .operations
            .remove(&canceled_prompt_id);
        self.prompt_coordination
            .prompt_runtime
            .context_limits
            .remove(&canceled_prompt_id);
        self.prompt_coordination
            .prompt_runtime
            .context_size_alerts
            .remove(&canceled_prompt_id);
        self.prompt_coordination
            .prompt_runtime
            .compaction_policies
            .remove(&canceled_prompt_id);
        self.prompt_coordination
            .prompt_runtime
            .semantic_output
            .remove(&canceled_prompt_id);
        self.fail_pending_initial_prompts(
            cid,
            tau_proto::AgentPromptFailureStage::Canceled,
            "initial prompt was canceled",
        );
        if let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
            conv.dispatch.pending_cancel = None;
            conv.turn.work_status.clear_working_reminder();
            conv.dispatch.clear_pending_prompts();
            conv.dispatch.in_flight_prompt = None;
            if matches!(
                &conv.dispatch.activation_dispatch,
                crate::agent::ActivationDispatchState::DispatchUncertain {
                    owner: crate::agent::InferenceCheckpointOwner::Inference,
                    agent_prompt_id,
                    ..
                } if agent_prompt_id == &canceled_prompt_id
            ) {
                conv.dispatch.activation_dispatch = path_crate_agent::ActivationDispatchState::None;
            }
        }
        self.invalidate_working_status_after_unsuccessful_terminal(cid);
        self.set_agent_turn_state(cid, AgentTurnState::Idle);
    }

    /// Records a durable terminal outcome when cancellation targets an active
    /// standalone compaction prompt.
    pub(super) fn cancel_running_compaction(&mut self, cid: &AgentId, prompt_id: &AgentPromptId) {
        self.prompt_coordination
            .compaction_runtime
            .images
            .cancel(prompt_id);
        let transaction = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|conv| match &conv.dispatch.activation_dispatch {
                path_crate_agent::ActivationDispatchState::Running {
                    id,
                    cut,
                    resume_through,
                    active_attempt_id: compact_prompt_id,
                    ..
                } if compact_prompt_id == prompt_id => Some((
                    conv.identity.agent_id.clone()?,
                    id.clone(),
                    *cut,
                    *resume_through,
                )),
                _ => None,
            });
        if let Some((agent_id, transaction_id, cut, resume_through)) = transaction {
            if self.cancel_parked_compaction_rejection(cid, &agent_id, prompt_id) {
                return;
            }
            // Running names the predecessor until successor publication.
            // Cancel the reservation rather than racing its owning failure.
            let tree = self.session_runtime.agent_store.agent(agent_id.as_str());
            if let Some(successor) = tree
                .and_then(|tree| tree.pending_compaction_successor(&transaction_id))
                .or_else(|| self.parked_compaction_failure(cid, &agent_id, &transaction_id))
                .and_then(local_summary_continuation::reserved_successor)
                .cloned()
            {
                self.prompt_coordination
                    .compaction_runtime
                    .suppress_start_for_cancellation(agent_id, successor);
                return;
            }
            // A suppressed successor may itself be waiting for its Cancelled
            // terminal while dispatch still names the predecessor.
            if matches!(tree.and_then(|tree| tree.standalone_compaction_recovery()), Some(tau_core::StandaloneCompactionRecovery::Interrupted(started)) if started.supersedes.as_ref() == Some(&transaction_id))
            {
                return;
            }
            // A previously received success may still own its provider route.
            // Carry that cleanup through rejected (and repeated) cancellation,
            // but never retire a route still awaiting its provider terminal.
            let finished_prompt_to_clear = self
                .prompt_coordination
                .prompt_runtime
                .pending_publish_completions
                .get(cid)
                .filter(|retained| retained.matches_compaction_outcome(&agent_id, &transaction_id))
                .and_then(|retained| match &retained.completion {
                    AgentPublishCompletion::OwedCompactionFact {
                        finished_prompt_to_clear,
                        ..
                    } => finished_prompt_to_clear.clone(),
                    _ => None,
                });
            self.publish_awaiting_cancelled_standalone_accounting(prompt_id);
            self.publish_event_for_agent_with_completion(
                cid,
                None,
                Event::AgentStandaloneCompactionFailed(
                    tau_proto::AgentStandaloneCompactionFailed {
                        agent_id,
                        transaction_id,
                        cut,
                        reason: tau_proto::StandaloneCompactionFailureReason::Cancelled,
                        resume_through,
                        context_retreat: None,
                        output_length_continuation: None,
                        error_category: None,
                        incomplete_response: None,
                    },
                ),
                Some(AgentPublishCompletion::OwedCompactionFact {
                    batch_parent: self
                        .selected_head_for_agent(cid)
                        .unwrap_or(tau_proto::AgentHead::Root),
                    finished_prompt_to_clear,
                }),
                false,
            );
        }
    }

    pub(super) fn finish_backgrounded_tool_cancelled_by_harness(
        &mut self,
        target: CancelTarget,
        completion_prompt_mode: BackgroundCompletionPromptMode,
    ) {
        if !self
            .tool_routing
            .tool_runtime
            .tool_turn
            .background_selected(&target.call_id)
        {
            return;
        }
        if !self
            .tool_routing
            .tool_runtime
            .tool_agents
            .contains_key(&target.call_id)
        {
            return;
        }
        if let Some(accepted) = self
            .prompt_coordination
            .compaction_runtime
            .accepted_manual_tools
            .values()
            .find(|accepted| {
                accepted
                    .request
                    .tool_source()
                    .is_some_and(|source| source.initiating_tool_call_id == target.call_id)
            })
            .cloned()
            && let Some(target_cid) = self
                .runtime_agent_id_for_target_agent(Some(accepted.request.target_agent_id.as_str()))
        {
            self.fail_accepted_manual_compaction(
                &target_cid,
                &accepted.request,
                tau_proto::ManualCompactionRequestFailureReason::Cancelled,
            );
            return;
        }
        if let Some((transaction_id, pending)) = self
            .prompt_coordination
            .compaction_runtime
            .model_tool_start_by_call(&target.call_id)
            && let Some(target_cid) =
                self.runtime_agent_id_for_target_agent(Some(pending.target_agent_id.as_str()))
        {
            let compact_prompt_id = self
                .agent_runtime
                .agent_registry
                .agents
                .get(&target_cid)
                .and_then(|agent| match &agent.dispatch.activation_dispatch {
                    path_crate_agent::ActivationDispatchState::Running {
                        id,
                        active_attempt_id: compact_prompt_id,
                        ..
                    } if *id == transaction_id => Some(compact_prompt_id.clone()),
                    _ => None,
                });
            if let Some(compact_prompt_id) = compact_prompt_id {
                self.cancel_running_compaction(&target_cid, &compact_prompt_id);
                return;
            }
        }
        // Complete the actual-running background call. Delegate teardown skips
        // model-visible completion prompts for work from a removed branch,
        // while live-branch turn cancellation keeps a queued internal notice so
        // the placeholder has an observable completion on that branch without
        // immediately auto-advancing the model.
        if let Some(cid) = self
            .tool_routing
            .tool_runtime
            .tool_agents
            .get(&target.call_id)
            .cloned()
        {
            self.observe_tool_terminal(
                &cid,
                &target.call_id,
                tau_proto::ToolTerminalCause::LifecycleTeardown,
            );
        }
        let error = ToolError {
            captured_output: None,
            presentation: Default::default(),
            call_id: target.call_id,
            tool_name: target.tool_name,
            tool_type: target.tool_type,
            message: "Tool call canceled".to_owned(),
            details: None,
            display: None,
            originator: PromptOriginator::User,
        };
        self.handle_background_tool_error_with_outcome(
            Some(crate::harness::harness_connection_id()),
            error,
            completion_prompt_mode,
            tau_proto::ToolTerminalCause::LifecycleTeardown,
            BackgroundErrorOutcome::Cancelled,
        );
    }

    pub(super) fn cancel_delegate_side_conversation(&mut self, target_call_id: &ToolCallId) {
        let Some((cid, turn_state)) =
            self.agent_runtime
                .agent_registry
                .agents
                .iter()
                .find_map(|(cid, conv)| {
                    if conv.identity.parent_tool_call_id.as_ref() != Some(target_call_id) {
                        return None;
                    }
                    Some((cid.clone(), conv.turn.turn_state.clone()))
                })
        else {
            return;
        };
        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
            agent.dispatch.terminating = true;
        }

        let mut cancelled_calls = match turn_state {
            AgentTurnState::ToolsRunning { remaining_calls } => remaining_calls.ordered_remaining(),
            _ => Vec::new(),
        };
        cancelled_calls.extend(
            self.tool_routing
                .tool_runtime
                .tool_turn
                .backgrounded_calls_for(&cid),
        );
        cancelled_calls.extend(self.background_completion_call_ids_for_teardown(&cid));
        cancelled_calls.sort();
        cancelled_calls.dedup();
        let foreground_pending = self.cancel_remaining_tool_calls(
            &cid,
            cancelled_calls,
            BackgroundCompletionPromptMode::DoNotQueue,
        );
        if !foreground_pending {
            self.finish_cancel_delegate_side_conversation(&cid);
        }
        if self.cancel_watch_retirement_publications(&cid) {
            self.drain_deferred_publishes();
            self.drain_publish_idle_dispatches();
        }
    }

    pub(super) fn finish_cancel_delegate_side_conversation(&mut self, cid: &AgentId) {
        let Some((session_id, spid, originator)) = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .map(|conv| {
                (
                    conv.identity.session_id.clone(),
                    conv.dispatch.in_flight_prompt.clone(),
                    conv.identity.originator.clone(),
                )
            })
        else {
            return;
        };
        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
            agent.dispatch.terminating = false;
        }
        let marked_owner = spid.as_ref().is_some_and(|prompt_id| {
            self.agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .and_then(|agent| agent.identity.agent_id.as_deref())
                .and_then(|agent_id| self.session_runtime.agent_store.agent(agent_id))
                .and_then(|tree| tree.marked_inference_through(prompt_id))
                .is_some()
        });
        if marked_owner {
            self.remove_agent_expected(cid);
            return;
        }
        self.cancel_pending_context_claim(cid);
        if let Some(spid) = spid {
            self.cancel_running_compaction(cid, &spid);
            self.prompt_coordination
                .prompt_runtime
                .semantic_output
                .remove(&spid);
            self.prompt_coordination
                .canceled_prompts
                .insert(spid.clone());
            self.publish_prompt_terminated(
                session_id.clone(),
                spid.clone(),
                AgentPromptTerminationReason::Canceled,
                originator,
            );
            self.remember_ephemeral_provider_prompt(&spid);
            self.prompt_coordination.prompt_runtime.agents.remove(&spid);
            self.prompt_coordination
                .prompt_runtime
                .operations
                .remove(&spid);
            self.prompt_coordination
                .prompt_runtime
                .context_limits
                .remove(&spid);
            self.prompt_coordination
                .prompt_runtime
                .context_size_alerts
                .remove(&spid);
            self.prompt_coordination
                .prompt_runtime
                .compaction_policies
                .remove(&spid);
            self.publish_event(
                None,
                Event::UiCancelPrompt(UiCancelPrompt {
                    session_id,
                    target_agent_id: self.target_agent_id_for_agent(cid),
                    agent_prompt_id: Some(spid),
                }),
            );
        }
        self.release_start_agent_request(cid);
        self.remove_agent_expected(cid);
        self.try_advance_queue();
    }
    pub(super) fn is_ui_client(&self, client_id: &tau_proto::ConnectionId) -> bool {
        self.runtime_io
            .bus
            .connection(client_id)
            .is_some_and(|connection| connection.kind == ClientKind::Ui)
    }

    pub(super) fn is_attached_socket_ui(&self, client_id: &tau_proto::ConnectionId) -> bool {
        self.runtime_io
            .bus
            .connection(client_id)
            .is_some_and(|connection| {
                connection.kind == ClientKind::Ui && connection.origin == ConnectionOrigin::Socket
            })
            && !self.ui_runtime.runtime_probe_peers.contains(client_id)
            && !self
                .peer_messaging
                .external_message_peers
                .contains(client_id)
    }

    #[cfg(test)]
    pub(super) fn handle_client_ui_event(
        &mut self,
        client_id: &tau_proto::ConnectionId,
        event: Event,
    ) -> Result<(bool, Option<Event>), HarnessError> {
        self.handle_client_ui_event_at(client_id, event, Instant::now())
    }

    /// Classify one UI event while retaining its transport receipt timestamp.
    pub(super) fn handle_client_ui_event_at(
        &mut self,
        client_id: &tau_proto::ConnectionId,
        event: Event,
        received_at: Instant,
    ) -> Result<(bool, Option<Event>), HarnessError> {
        match event {
            Event::UiRoleSelect(select) => self
                .handle_ui_role_select(client_id, select)
                .map(|keep_going| (keep_going, None)),
            Event::UiAgentModelSelect(select) => self
                .handle_ui_agent_model_select(client_id, select)
                .map(|keep_going| (keep_going, None)),
            Event::UiAgentEffortSelect(select) => self
                .handle_ui_agent_effort_select(client_id, select)
                .map(|keep_going| (keep_going, None)),
            Event::UiRoleUpdate(req) => self
                .handle_ui_role_update(client_id, req)
                .map(|keep_going| (keep_going, None)),
            Event::UiPromptSubmitted(prompt) => {
                if self.is_attached_socket_ui(client_id) {
                    self.handle_authenticated_ui_prompt_submitted_at(client_id, prompt, received_at)
                        .map(|keep_going| (keep_going, None))
                } else {
                    Ok((true, None))
                }
            }
            Event::ActionInvoke(invoke) => self
                .handle_action_invoke(client_id, invoke)
                .map(|keep_going| (keep_going, None)),
            Event::ActionSchemaDeclared(_)
            | Event::ActionSchemaPublished(_)
            | Event::ActionResultReported(_)
            | Event::ActionResult(_)
            | Event::ActionErrorReported(_)
            | Event::ActionError(_) => Ok((true, None)),
            Event::UiCreateAgent(req) => {
                if self.is_attached_socket_ui(client_id) {
                    self.handle_ui_create_agent_from(client_id, req)
                        .map(|keep_going| (keep_going, None))
                } else {
                    Ok((true, None))
                }
            }
            Event::UiSetAgentDisplayName(req) => self
                .handle_ui_set_agent_display_name(client_id, req)
                .map(|keep_going| (keep_going, None)),
            Event::UiNavigateTree(req) => self
                .handle_ui_navigate_tree(client_id, req)
                .map(|keep_going| (keep_going, None)),
            Event::UiCancelPrompt(req) => {
                self.handle_cancel_prompt(client_id, &req);
                Ok((true, None))
            }
            Event::UiRetryPrompt(req) => {
                self.handle_retry_prompt(client_id, req);
                Ok((true, None))
            }
            Event::UiSetAgentNavigationMode(req) => {
                let is_ui = self.runtime_io.bus.connections().iter().any(|connection| {
                    connection.id == **client_id && connection.kind == tau_proto::ClientKind::Ui
                }) && !self
                    .peer_messaging
                    .external_message_peers
                    .iter()
                    .any(|connection_id| connection_id == client_id);
                if is_ui {
                    self.handle_set_agent_navigation_mode(client_id, req);
                }
                Ok((true, None))
            }
            Event::UiRecallQueuedPrompt(req) => {
                self.handle_recall_queued_prompt(&req);
                Ok((true, None))
            }
            other => Ok((true, Some(other))),
        }
    }

    /// Sends the process-local onboarding hint only to the spawning interactive
    /// UI, directing setup when no accepted provider model routes are
    /// available.
    pub(crate) fn send_introduction_notice_to_initial_client(
        &mut self,
        initial_client_id: Option<&tau_proto::ConnectionId>,
    ) {
        let Some(client_id) = initial_client_id.filter(|_| {
            self.config
                .accepted_harness_settings
                .show_introduction_notice
        }) else {
            return;
        };
        let message = if self.provider_runtime.model_info.is_empty() {
            "Welcome to Tau! No usable LLM provider is available. Run `tau provider add`, then restart Tau."
        } else {
            "Welcome to Tau! Ask your model to introduce you to Tau, or ask it to hide this message."
        };
        self.send_direct_harness_notice(
            client_id,
            tau_proto::notice_kind::HARNESS_INTRODUCTION,
            tau_proto::NoticeLevel::Info,
            tau_proto::NoticePurpose::Diagnostic,
            message.to_owned(),
        );
    }

    /// A role edit may change a pinned agent even when the default is
    /// unchanged.
    fn effective_agent_models(&self) -> Vec<(AgentId, Option<ModelId>)> {
        self.agent_runtime
            .agent_registry
            .agents
            .iter()
            .map(|(id, agent)| (id.clone(), self.model_for_agent_role(agent)))
            .collect()
    }

    fn advance_after_role_change(
        &mut self,
        previous: Vec<(AgentId, Option<ModelId>)>,
        was_empty: bool,
    ) {
        if previous.iter().any(|(id, model)| {
            self.agent_runtime
                .agent_registry
                .agents
                .get(id)
                .is_some_and(|agent| self.model_for_agent_role(agent) != *model)
        }) {
            self.advance_after_model_change();
        } else if was_empty
            && self.config.selected_model.is_some()
            && self.session_runtime.turn_state.is_idle()
        {
            self.try_advance_queue();
        }
    }

    fn advance_after_model_change(&mut self) {
        self.drain_publish_idle_dispatches();
        self.try_advance_queue();
    }

    pub(super) fn handle_ui_role_select(
        &mut self,
        client_id: &tau_proto::ConnectionId,
        select: tau_proto::UiRoleSelect,
    ) -> Result<bool, HarnessError> {
        if !self.config.available_roles.contains_key(&select.role) {
            let message = self
                .config
                .disabled_role_reasons
                .get(&select.role)
                .map(|reason| reason.message.clone())
                .unwrap_or_else(|| format!("unknown role: {}", select.role));
            self.send_ui_error_response(client_id, message);
            return Ok(true);
        }

        self.clear_cache_refreshes(tau_proto::ProviderCacheRefreshCancelReason::PolicyChanged);
        let was_empty = self.config.selected_model.is_none();
        let previous = self.effective_agent_models();
        self.config.selected_role = select.role.clone();
        self.reconcile_selected_model_with_available();
        self.reconcile_agent_context_usage_models();
        if self.config.selected_model.is_none() {
            self.send_ui_error_response(
                client_id,
                format!("role `{}` has no available model", select.role),
            );
        }
        self.publish_current_model_state();
        self.advance_after_role_change(previous, was_empty);
        Ok(true)
    }

    pub(super) fn handle_ui_agent_model_select(
        &mut self,
        client_id: &tau_proto::ConnectionId,
        select: tau_proto::UiAgentModelSelect,
    ) -> Result<bool, HarnessError> {
        let resolved = self.resolve_context_model(&select.model);
        if !self.provider_runtime.available_models.contains(&resolved) {
            self.send_ui_error_response(client_id, format!("unknown model: {}", select.model));
            return Ok(true);
        }
        let cid = if let Some(target_agent_id) = select.target_agent_id.as_deref() {
            self.runtime_agent_id_for_target_agent(Some(target_agent_id))
        } else {
            let mut matches =
                self.agent_runtime
                    .agent_registry
                    .agents
                    .iter()
                    .filter_map(|(cid, conv)| {
                        (conv.identity.session_id == select.session_id
                            && conv.identity.originator.is_user()
                            && conv.identity.agent_id.is_some())
                        .then_some(cid.clone())
                    });
            let first = matches.next();
            if matches.next().is_some() {
                None
            } else {
                first
            }
        };
        let Some(cid) = cid else {
            self.send_ui_error_response(client_id, ":model: no selected agent to update");
            return Ok(true);
        };
        let previous_usage_model = self
            .agent_runtime
            .agent_registry
            .agents
            .get(&cid)
            .and_then(|conv| conv.execution.context_usage_model.clone());
        let Some(conv) = self.agent_runtime.agent_registry.agents.get(&cid) else {
            self.send_ui_error_response(client_id, ":model: selected agent is not loaded");
            return Ok(true);
        };
        if conv.identity.session_id != select.session_id {
            self.send_ui_error_response(client_id, ":model: selected agent is not in this session");
            return Ok(true);
        }
        if let Some(tree) = conv
            .identity
            .agent_id
            .as_deref()
            .and_then(|agent| self.session_runtime.agent_store.agent(agent))
            && let Err(message) = crate::prompt::assemble_prompt_context_for_provider(
                tree,
                conv.selected_prompt_context_head(),
                None,
                &resolved.provider,
                &self.compatible_provider_replay_sources(&resolved),
            )
        {
            self.send_ui_error_response(client_id, message);
            return Ok(true);
        }
        let model_changed = self.model_for_agent_role(conv).as_ref() != Some(&resolved);
        self.clear_cache_refreshes(tau_proto::ProviderCacheRefreshCancelReason::ModelChanged);
        let conv = self
            .agent_runtime
            .agent_registry
            .agents
            .get_mut(&cid)
            .expect("selected agent remains loaded");
        conv.turn.idle_compaction = None;
        if model_changed {
            conv.dispatch.invalidate_inline_compaction();
        }
        conv.identity.model_override = Some(select.model.clone());
        *conv.identity.context_model.get_mut() = Some(crate::agent::ContextModelSelection {
            requested: select.model.clone(),
            resolved: resolved.clone(),
        });
        let agent_name = conv
            .identity
            .display_name
            .clone()
            .or_else(|| conv.identity.agent_id.as_ref().map(ToString::to_string))
            .unwrap_or_else(|| cid.to_string());
        if previous_usage_model.as_ref() != Some(&resolved) {
            self.clear_agent_context_usage(&cid);
        }
        self.refresh_unclaimed_provider_attempt(&cid);
        self.send_ui_response(
            client_id,
            format!("agent `{agent_name}` model set to {}", select.model),
        );
        if model_changed {
            self.advance_after_model_change();
        }
        Ok(true)
    }

    pub(super) fn handle_ui_agent_effort_select(
        &mut self,
        client_id: &tau_proto::ConnectionId,
        select: tau_proto::UiAgentEffortSelect,
    ) -> Result<bool, HarnessError> {
        if select.effort.is_some_and(|effort| !effort.is_nominal()) {
            self.send_ui_error_response(
                client_id,
                ":effort: absolute reasoning intensity must be between 0.0 and 1.0",
            );
            return Ok(true);
        }
        let cid = if let Some(target_agent_id) = select.target_agent_id.as_deref() {
            self.runtime_agent_id_for_target_agent(Some(target_agent_id))
        } else {
            let mut matches =
                self.agent_runtime
                    .agent_registry
                    .agents
                    .iter()
                    .filter_map(|(cid, conv)| {
                        (conv.identity.session_id == select.session_id
                            && conv.identity.originator.is_user()
                            && conv.identity.agent_id.is_some())
                        .then_some(cid.clone())
                    });
            let first = matches.next();
            if matches.next().is_some() {
                None
            } else {
                first
            }
        };
        let Some(cid) = cid else {
            self.send_ui_error_response(client_id, ":effort: no selected agent to update");
            return Ok(true);
        };
        let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(&cid) else {
            self.send_ui_error_response(client_id, ":effort: selected agent is not loaded");
            return Ok(true);
        };
        if conv.identity.session_id != select.session_id {
            self.send_ui_error_response(
                client_id,
                ":effort: selected agent is not in this session",
            );
            return Ok(true);
        }
        conv.identity.effort_override = select.effort;
        let agent_name = conv
            .identity
            .display_name
            .clone()
            .or_else(|| conv.identity.agent_id.as_ref().map(ToString::to_string))
            .unwrap_or_else(|| cid.to_string());
        let message = select.effort.map_or_else(
            || format!("agent `{agent_name}` effort reset to its role default"),
            |effort| format!("agent `{agent_name}` effort set to {effort}"),
        );
        self.send_ui_response(client_id, message);
        Ok(true)
    }

    pub(super) fn handle_ui_role_update(
        &mut self,
        client_id: &tau_proto::ConnectionId,
        req: tau_proto::UiRoleUpdate,
    ) -> Result<bool, HarnessError> {
        if matches!(
            &req.action,
            tau_proto::UiRoleUpdateAction::SetEffort {
                effort: Some(intent)
            } if !intent.is_nominal()
        ) {
            self.send_ui_error_response(
                client_id,
                ":role: absolute reasoning intensity must be between 0.0 and 1.0",
            );
            return Ok(true);
        }
        if let Some(reason) = self.config.disabled_role_reasons.get(&req.role) {
            self.send_ui_error_response(
                client_id,
                format!(
                    ":role: role `{}` is disabled by configuration: {}",
                    req.role, reason.message
                ),
            );
            return Ok(true);
        }
        let previous = self.effective_agent_models();
        let mut selected_role_changed = false;
        let selected_was_empty = self.config.selected_model.is_none();
        match req.action {
            tau_proto::UiRoleUpdateAction::Delete => {
                selected_role_changed = self.handle_ui_role_delete(client_id, req.role)?;
            }
            action => {
                if let Some(next_role) = self.role_after_update(&req.role, action) {
                    self.clear_cache_refreshes(
                        tau_proto::ProviderCacheRefreshCancelReason::PolicyChanged,
                    );
                    self.config
                        .available_roles
                        .insert(req.role.clone(), next_role.clone());
                    self.config
                        .role_overrides
                        .insert(req.role.clone(), next_role);
                    selected_role_changed = self.config.selected_role == req.role;
                }
            }
        }
        self.reconcile_agent_context_usage_models();
        if selected_role_changed {
            self.reconcile_selected_model_with_available();
            self.publish_current_model_state();
        }
        self.advance_after_role_change(previous, selected_was_empty);
        self.publish_event(
            None,
            Event::HarnessRolesAvailable(tau_proto::HarnessRolesAvailable {
                roles: role_infos(
                    &self.config.accepted_harness_settings.provider_aliases,
                    &self.provider_runtime.model_info,
                    &self.config.available_roles,
                    &self.provider_runtime.available_models,
                ),
                groups: self.current_role_groups(),
                custom_prompts: self.config.custom_prompts.clone(),
            }),
        );
        self.publish_delegate_roles_context();
        self.refresh_unclaimed_provider_attempts();
        Ok(true)
    }

    pub(super) fn handle_ui_role_delete(
        &mut self,
        client_id: &tau_proto::ConnectionId,
        role_name: String,
    ) -> Result<bool, HarnessError> {
        let was_selected = self.config.selected_role == role_name;
        let configured_role = self
            .config
            .accepted_harness_settings
            .roles
            .get(&role_name)
            .cloned();

        if configured_role.is_none()
            && (self.config.available_roles.is_empty()
                || (self.config.available_roles.len() == 1
                    && self.config.available_roles.contains_key(&role_name)))
        {
            self.send_ui_error_response(client_id, ":role: cannot delete the last role");
            return Ok(false);
        }

        self.clear_cache_refreshes(tau_proto::ProviderCacheRefreshCancelReason::PolicyChanged);
        self.config.role_overrides.remove(&role_name);
        if let Some(role) = configured_role {
            self.config.available_roles.insert(role_name, role);
            return Ok(was_selected);
        }

        self.config.available_roles.remove(&role_name);
        if was_selected {
            self.config.selected_role = fallback_role(&self.config.available_roles);
            return Ok(true);
        }
        Ok(false)
    }

    #[cfg(test)]
    pub(super) fn handle_authenticated_ui_prompt_submitted(
        &mut self,
        client_id: &tau_proto::ConnectionId,
        prompt: tau_proto::UiPromptSubmitted,
    ) -> Result<bool, HarnessError> {
        self.handle_authenticated_ui_prompt_submitted_at(client_id, prompt, Instant::now())
    }

    /// Freeze delivery advice before asynchronous UI interaction publication.
    pub(super) fn handle_authenticated_ui_prompt_submitted_at(
        &mut self,
        client_id: &tau_proto::ConnectionId,
        prompt: tau_proto::UiPromptSubmitted,
        received_at: Instant,
    ) -> Result<bool, HarnessError> {
        let agent_id = &prompt.agent_id;
        let is_user_interaction =
            prompt.originator.is_user() && !prompt.message_class.is_internal();
        let mut pending = Self::pending_authenticated_ui_prompt(
            prompt.text.clone(),
            prompt.message_class,
            is_user_interaction,
            prompt.ctx_id.clone(),
        );
        if is_user_interaction && pending.ctx_id.is_some() {
            pending.response_schema = prompt.response_schema;
        }
        let advice = match prompt.delivery_delay {
            Some(tau_proto::UiPromptDelivery::Delay(delay)) => Some(delay),
            _ if !is_user_interaction => Some(Duration::MAX),
            _ => None,
        };
        pending.delivery_schedule = if is_user_interaction
            && matches!(
                prompt.delivery_delay,
                Some(tau_proto::UiPromptDelivery::Policy(
                    tau_proto::UiPromptActivationPolicy::WhenQuiescent
                ))
            ) {
            Some(path_crate_agent::DeliverySchedule::when_quiescent(
                received_at,
            ))
        } else {
            match path_crate_agent::DeliverySchedule::advised(
                received_at,
                advice,
                self.config
                    .accepted_harness_settings
                    .notification_delivery
                    .user_prompt,
            ) {
                Ok(schedule) => Some(schedule.unwrap_or_else(|| {
                    path_crate_agent::DeliverySchedule::replay_ready(received_at)
                })),
                Err(reason) => {
                    self.send_ui_error_response(client_id, reason);
                    return Ok(true);
                }
            }
        };
        let will_accept = prompt.session_id == self.session_runtime.current_session_id
            && self
                .agent_runtime
                .agent_registry
                .agent_routes
                .get(agent_id)
                .and_then(|cid| self.agent_runtime.agent_registry.agents.get(cid))
                .is_some_and(|agent| !agent.dispatch.terminating);
        if will_accept
            && is_user_interaction
            && (!self
                .agent_runtime
                .agent_registry
                .session_loaded
                .contains(&prompt.agent_id)
                || !self
                    .agent_runtime
                    .agent_registry
                    .navigation_modes
                    .contains_key(&prompt.agent_id))
        {
            tracing::error!(
                target: "tau_harness",
                agent_id = agent_id.as_str(),
                "routable prompt target is missing loaded membership or navigation mode"
            );
            return Ok(true);
        }
        if is_user_interaction
            && !prompt.literal
            && user_skill_invocation::parse_user_skill_command(&prompt.text).is_some()
        {
            let cid = will_accept
                .then(|| self.agent_runtime.agent_registry.agent_routes[agent_id.as_str()].clone());
            pending.expand_user_skill_on_dispatch = cid
                .is_some_and(|cid| self.refresh_discovery_if_due(&cid))
                || self
                    .prompt_coordination
                    .context_discovery
                    .pending_agents
                    .contains_key(agent_id)
                || self.user_skill_address(agent_id, &prompt.text).is_some();
            if !pending.expand_user_skill_on_dispatch {
                match self.expand_user_skill_command(agent_id, &prompt.text) {
                    Ok((text, spans)) => {
                        pending.recall_text = Some(std::mem::replace(&mut pending.text, text));
                        pending.trusted_internal_spans = spans;
                    }
                    Err(message) => {
                        self.send_ui_error_response(client_id, message);
                        return Ok(true);
                    }
                }
            }
        }
        if will_accept
            && pending.submission_source == tau_proto::PromptSubmissionSource::HumanUi
            && !pending.is_internal()
        {
            let cid = &self.agent_runtime.agent_registry.agent_routes[agent_id.as_str()];
            pending.user_response_baseline = Some(
                self.agent_runtime.agent_registry.agents[cid]
                    .dispatch
                    .visible_response_generation,
            );
        }
        if will_accept && is_user_interaction {
            let cid = self.agent_runtime.agent_registry.agent_routes[agent_id.as_str()].clone();
            let admission = if prompt.text.is_empty()
                && prompt.delivery_delay == Some(tau_proto::UiPromptDelivery::Delay(Duration::ZERO))
            {
                UiInteractionAdmission::Flush
            } else {
                UiInteractionAdmission::Prompt(Box::new(pending))
            };
            self.enqueue_ui_interaction(client_id, cid, prompt.agent_id, admission);
            return Ok(true);
        }
        let submission =
            self.submit_prompt_to_agent(prompt.session_id, agent_id.as_str(), pending)?;
        if let PromptSubmission::Rejected { reason } = &submission {
            self.send_ui_error_response(client_id, reason.clone());
        }
        debug_assert_eq!(
            matches!(submission, PromptSubmission::Rejected { .. }),
            !will_accept
        );
        Ok(true)
    }

    /// Classify an authenticated UI prompt and move its already-expanded text
    /// into the selected pending prompt.
    pub(super) fn pending_authenticated_ui_prompt(
        text: String,
        message_class: tau_proto::PromptMessageClass,
        is_user_interaction: bool,
        ctx_id: Option<String>,
    ) -> PendingPrompt {
        let pending = if message_class.is_internal() {
            PendingPrompt::untrusted_internal(text)
        } else if is_user_interaction {
            PendingPrompt::human_ui_watch_notified(text)
        } else {
            PendingPrompt::human_ui(text)
        };
        pending.with_ctx_id(ctx_id)
    }

    pub(super) fn expand_user_skill_command(
        &mut self,
        agent_id: &tau_proto::AgentId,
        text: &str,
    ) -> Result<(String, Vec<tau_proto::TrustedInternalSpan>), String> {
        let Some((name, args)) = user_skill_invocation::parse_user_skill_command(text) else {
            return Ok((text.to_owned(), Vec::new()));
        };
        if let Some(message) = tau_skills::skill_name_validation_message(name) {
            let message = format!(":skill: invalid skill name `{name}`: {message}");
            self.emit_info(&message);
            return Err(message);
        }
        let skill_name = tau_proto::SkillName::from(name.to_owned());
        let Some(skills) = self
            .prompt_coordination
            .context_discovery
            .frozen_agents
            .get(agent_id)
            .map(|snapshot| &snapshot.skills)
        else {
            let message = format!(":skill: agent `{agent_id}` has no finalized discovery snapshot");
            self.emit_info(&message);
            return Err(message);
        };
        let Some(skill) = skills.get(&skill_name).cloned() else {
            let message = format!(":skill: unknown skill `{name}`");
            self.emit_info(&message);
            return Err(message);
        };
        if !skill.user_invocable {
            let message = format!(":skill: skill `{name}` is not user-invocable");
            self.emit_info(&message);
            return Err(message);
        }
        let loaded = user_skill_invocation::read_user_invoked_skill_body(&skill.source);
        self.format_explicit_skill(name, args, &skill, loaded)
    }

    pub(super) fn format_explicit_skill(
        &mut self,
        name: &str,
        args: &str,
        skill: &DiscoveredSkill,
        loaded: Result<tau_skills::PreparedSkillContent, String>,
    ) -> Result<(String, Vec<tau_proto::TrustedInternalSpan>), String> {
        match loaded {
            Ok(loaded) => {
                if let Some(warning) = &loaded.frontmatter_warning {
                    self.emit_context_frontmatter_warning(
                        Path::new(&skill.source.label()),
                        warning,
                    );
                }
                if loaded.truncated {
                    self.emit_info_important(&format!(
                        "skill too long: {} truncated to {} bytes while invoking {name}",
                        skill.source.label(),
                        user_skill_invocation::MAX_USER_INVOKED_SKILL_BYTES
                    ));
                }
                let mut text = user_skill_invocation::format_user_invoked_skill_prompt(
                    name,
                    &skill.source,
                    &loaded.model_body,
                    loaded.truncated.then_some(loaded.total_bytes),
                    "",
                );
                let end = u32::try_from(text.len()).expect("bounded skill body fits u32");
                let authority = match skill.source {
                    DiscoveredSkillSource::BuiltIn { .. } => tau_proto::ContextAuthority::System,
                    DiscoveredSkillSource::Catalog { .. } => skill.scope.authority(),
                };
                if !args.is_empty() {
                    text.push_str("\n\n");
                    text.push_str(args);
                }
                Ok((
                    text,
                    vec![tau_proto::TrustedInternalSpan {
                        authority,
                        envelope: Some(tau_proto::SemanticEnvelope::Skill),
                        start: 0,
                        end,
                    }],
                ))
            }
            Err(message) => Err(self.report_explicit_skill_load_failure(name, &message)),
        }
    }

    /// Report the same diagnostic for both admission and read failures.
    pub(super) fn report_explicit_skill_load_failure(&mut self, name: &str, error: &str) -> String {
        let message = format!(":skill: failed to load `{name}`: {error}");
        self.emit_info(&message);
        message
    }

    pub(super) fn resolve_pending_user_skill_for_agent(
        &mut self,
        cid: &AgentId,
        prompt: &mut PendingPrompt,
    ) -> Result<(), String> {
        if !prompt.expand_user_skill_on_dispatch {
            return Ok(());
        }
        let Some(agent_id) = self.target_agent_id_for_agent(cid) else {
            return Err("created agent route is unavailable".to_owned());
        };
        let (text, spans) = self.expand_user_skill_command(&agent_id, &prompt.text)?;
        prompt.recall_text = Some(std::mem::replace(&mut prompt.text, text));
        prompt.trusted_internal_spans = spans;
        prompt.expand_user_skill_on_dispatch = false;
        Ok(())
    }

    pub(super) fn handle_ui_set_agent_display_name(
        &mut self,
        client_id: &tau_proto::ConnectionId,
        req: tau_proto::UiSetAgentDisplayName,
    ) -> Result<bool, HarnessError> {
        if req.session_id != self.session_runtime.current_session_id {
            self.send_ui_error_response(
                client_id,
                format!(
                    "harness is bound to session `{}`; agent-name request for `{}` rejected",
                    self.session_runtime.current_session_id.as_str(),
                    req.session_id.as_str()
                ),
            );
            return Ok(true);
        }
        let display_name = normalize_display_name(Some(&req.display_name));
        let Some(display_name) = display_name else {
            self.send_ui_error_response(client_id, "agent display name must not be empty");
            return Ok(true);
        };
        let agent_id = &req.agent_id;
        let Some(cid) = self
            .agent_runtime
            .agent_registry
            .agent_routes
            .get(agent_id)
            .cloned()
        else {
            self.send_ui_error_response(client_id, format!("unknown agent: {agent_id}"));
            return Ok(true);
        };
        self.publish_for_agent(
            &cid,
            Event::AgentDisplayNameSet(tau_proto::AgentDisplayNameSet {
                agent_id: req.agent_id,
                display_name,
            }),
        );
        Ok(true)
    }

    pub(super) fn handle_ui_navigate_tree(
        &mut self,
        client_id: &tau_proto::ConnectionId,
        req: tau_proto::UiNavigateTree,
    ) -> Result<bool, HarnessError> {
        // Validate the requested target against *this* harness's bound
        // session before publishing. The durable branch-state fact is
        // agent-owned (`agent.head_moved`), not the UI-scoped request.
        if let Some((cid, agent_id, head)) = self.validate_navigate_tree_target(
            client_id,
            &req.session_id,
            req.target_agent_id.as_deref(),
            req.target,
        ) {
            self.enqueue_ui_interaction(
                client_id,
                cid,
                agent_id,
                UiInteractionAdmission::Navigate(head),
            );
        }
        Ok(true)
    }

    pub(super) fn runtime_agent_id_for_target_agent(
        &self,
        target_agent_id: Option<&str>,
    ) -> Option<AgentId> {
        self.agent_runtime
            .agent_registry
            .agent_routes
            .get(target_agent_id?)
            .cloned()
    }

    pub(super) fn target_agent_id_for_agent(&self, cid: &AgentId) -> Option<AgentId> {
        self.agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|conv| conv.identity.agent_id.clone())
    }

    pub(super) fn cancel_remaining_tool_calls(
        &mut self,
        cid: &AgentId,
        remaining_calls: Vec<ToolCallId>,
        background_completion_prompt_mode: BackgroundCompletionPromptMode,
    ) -> bool {
        // Terminal publication can park or retry. The wait ends at
        // cancellation.
        for call_id in &remaining_calls {
            self.leave_cache_refresh_tool_window(call_id.as_str());
        }
        let remaining: std::collections::HashSet<ToolCallId> =
            remaining_calls.iter().cloned().collect();
        let mut to_cancel: Vec<CancelTarget> = self
            .tool_routing
            .tool_runtime
            .tool_turn
            .cancel_queued_for(cid, &remaining)
            .into_iter()
            .map(|(call_id, tool_name, tool_type)| CancelTarget {
                call_id,
                tool_name,
                tool_type,
                backgrounded: false,
            })
            .collect();
        let retained_terminal_call = self
            .prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .get(cid)
            .and_then(|entry| match &entry.completion {
                AgentPublishCompletion::ToolTerminal { call_id, .. } => Some(call_id.clone()),
                _ => None,
            });
        let runtime = &self.tool_routing.tool_runtime;
        let terminal_owned = |id: &ToolCallId| {
            retained_terminal_call.as_ref() == Some(id)
                || runtime.retained_terminals.contains_key(id)
                || runtime.pending_terminal_observations.contains_key(id)
        };
        to_cancel.retain(|target| !terminal_owned(&target.call_id));
        let mut foreground_call_ids = Vec::new();
        for call_id in remaining_calls {
            if terminal_owned(&call_id) {
                // A terminal parked in interception owns the call even before
                // its first append attempt. Keep the turn open until commit.
                if !runtime.tool_turn.is_backgrounded(&call_id) {
                    foreground_call_ids.push(call_id);
                }
                continue;
            }
            if to_cancel.iter().any(|target| target.call_id == call_id) {
                continue;
            }
            let Some(tool) = self
                .tool_routing
                .tool_runtime
                .pending_tools
                .get(&call_id)
                .cloned()
            else {
                continue;
            };
            let backgrounded = self
                .tool_routing
                .tool_runtime
                .tool_turn
                .is_backgrounded(&call_id);
            to_cancel.push(CancelTarget {
                call_id,
                tool_name: tool.name,
                tool_type: tool.tool_type,
                backgrounded,
            });
        }

        self.claim_waits_for_teardown(cid, to_cancel.iter().map(|target| &target.call_id));
        for target in to_cancel {
            self.discard_retained_start(&target.call_id);
            // Background skill cancellation normally activates inference.
            // Let teardown publish its typed cancellation with a passive
            // notice (or none on unload), even if the request commits inline.
            if self.cancel_target_should_finish_as_background_error(&target) {
                self.retire_skill_tool(&target.call_id);
            }
            self.publish_event(
                Some(crate::harness::harness_connection_id()),
                Event::ToolCancelRequest(tau_proto::ToolCancelRequest {
                    target_call_id: target.call_id.clone(),
                }),
            );
            let background = self.cancel_target_should_finish_as_background_error(&target);
            let runtime = &self.tool_routing.tool_runtime;
            if runtime.images.is_settling(&target.call_id)
                || runtime
                    .pending_terminal_observations
                    .contains_key(&target.call_id)
            {
                // The request already submitted a terminal, possibly parked
                // in interception. Only foreground calls hold this turn open.
                if !background {
                    foreground_call_ids.push(target.call_id);
                }
                continue;
            }
            if background {
                // A background placeholder is already the foreground terminal
                // result. After broadcasting cancellation, synthesize a
                // background error only if no synchronous handler completed the
                // call while processing the request.
                let call_id = target.call_id.clone();
                if matches!(
                    background_completion_prompt_mode,
                    BackgroundCompletionPromptMode::QueuePassive
                ) {
                    self.tool_routing
                        .tool_runtime
                        .suppressed_background_completion_prompts
                        .remove(&(cid.clone(), call_id.clone()));
                }
                self.finish_backgrounded_tool_cancelled_by_harness(
                    target,
                    background_completion_prompt_mode,
                );
                if matches!(
                    background_completion_prompt_mode,
                    BackgroundCompletionPromptMode::QueuePassive
                ) {
                    self.queue_existing_passive_background_completion_prompt(cid, &call_id);
                }
                continue;
            }
            if !self
                .tool_routing
                .tool_runtime
                .pending_tools
                .contains_key(&target.call_id)
            {
                continue;
            }
            // If the request itself parked or was dropped, teardown owns
            // settlement. A late owner reply must not resume the search.
            self.retire_skill_tool(&target.call_id);
            self.tool_routing
                .tool_runtime
                .tool_agents
                .entry(target.call_id.clone())
                .or_insert_with(|| cid.clone());
            let call_id = target.call_id;
            let cancelled = ToolCancelled {
                output: None,
                captured_output: None,
                presentation: Default::default(),
                call_id: call_id.clone(),
                tool_name: target.tool_name,
                tool_type: target.tool_type,
                display: None,
            };
            if self.tool_terminal_has_open_durable_owner(cid, &call_id) {
                foreground_call_ids.push(call_id);
                self.observe_tool_terminal(
                    cid,
                    &cancelled.call_id,
                    tau_proto::ToolTerminalCause::LifecycleTeardown,
                );
                self.publish_for_agent(cid, Event::ToolCancelled(cancelled));
            } else {
                self.publish_event(
                    Some(crate::harness::harness_connection_id()),
                    Event::ToolCancelled(cancelled),
                );
                self.record_wait_tool_cancelled(cid, &HashSet::from([call_id.clone()]), None);
                self.finish_tool_call_runtime_state(call_id.as_str());
                self.clear_tool_call_tracking(call_id.as_str());
            }
        }
        retained_terminal_call.is_some()
            || self.retained_tool_terminal_agents().contains(cid)
            || foreground_call_ids
                .iter()
                .any(|call_id| self.tool_routing.tool_runtime.tool_agents.get(call_id) == Some(cid))
    }

    pub(super) fn cancel_target_should_finish_as_background_error(
        &self,
        target: &CancelTarget,
    ) -> bool {
        target.backgrounded
            || self
                .tool_routing
                .tool_runtime
                .tool_turn
                .background_selected(&target.call_id)
    }

    pub(crate) fn is_running_tool_call(&self, target_call_id: &ToolCallId) -> bool {
        self.tool_routing
            .tool_runtime
            .pending_tools
            .contains_key(target_call_id)
    }

    pub(crate) fn is_running_cancellable_tool_call_for(
        &self,
        conversation_id: &AgentId,
        target_call_id: &ToolCallId,
    ) -> bool {
        self.tool_routing
            .tool_runtime
            .pending_tools
            .get(target_call_id)
            .is_some_and(|tool| tool.cancellable)
            && self
                .tool_routing
                .tool_runtime
                .tool_agents
                .get(target_call_id)
                == Some(conversation_id)
    }

    pub(crate) fn is_completed_tool_call_for(
        &self,
        conversation_id: &AgentId,
        target_call_id: &ToolCallId,
    ) -> bool {
        self.tool_routing
            .tool_runtime
            .tombstones
            .completed_by_agent
            .get(conversation_id)
            .is_some_and(|calls| calls.contains(target_call_id))
    }

    pub(crate) fn publish_tool_cancel_request_for(
        &mut self,
        conversation_id: &AgentId,
        cancel_call: Option<tau_proto::ToolCallRef>,
        target_call_id: ToolCallId,
    ) -> Result<(), String> {
        self.enqueue_tool_cancellation(conversation_id, cancel_call, target_call_id, 0, None)
    }

    pub(crate) fn cancel_start_agent_request(
        &mut self,
        query_id: &str,
        target_call_id: &ToolCallId,
        suppress_background_completion_prompt: bool,
    ) -> Result<(), String> {
        let coordinated_start = self
            .agent_runtime
            .agent_registry
            .start_coordinator
            .operations
            .iter()
            .find_map(|(start_id, operation)| {
                (operation.pending.query.query_id == query_id
                    || operation.pending.query.tool_call_id.as_ref() == Some(target_call_id))
                .then_some((*start_id, operation.phase))
            });
        if let Some((start_id, phase)) = coordinated_start {
            self.emit_info("tool call cancellation request");
            if suppress_background_completion_prompt
                && let Some(owner) = self.wait_owner_for_call(target_call_id)
            {
                self.suppress_background_completion_prompt(&owner, target_call_id.clone());
            }
            if phase == StartPhase::AwaitAcceptedCommit {
                self.abort_preaccept_start(start_id, tau_proto::AgentStartFailure::Canceled);
            } else {
                self.begin_start_failure(start_id, tau_proto::AgentStartFailure::Canceled);
            }
            return Ok(());
        }
        let mut source_id = None;
        let mut stopped_pending_agent_ids = Vec::new();
        self.agent_runtime
            .agent_registry
            .pending_start_requests
            .retain(|pending| {
                let is_canceled = pending.query.query_id == query_id
                    || pending.query.tool_call_id.as_ref() == Some(target_call_id);
                if is_canceled {
                    source_id = Some(pending.source_id.clone());
                    stopped_pending_agent_ids.push(crate::parse_agent_id(&pending.agent_id));
                }
                !is_canceled
            });
        self.agent_runtime
            .agent_registry
            .stopped_ids
            .extend(stopped_pending_agent_ids);

        if source_id.is_none() {
            source_id = self
                .agent_runtime
                .agent_registry
                .agents
                .iter()
                .find_map(|(_, conv)| {
                    if conv.identity.parent_tool_call_id.as_ref() != Some(target_call_id) {
                        return None;
                    }
                    conv.identity.source_connection.clone()
                });
        }
        let Some(source_id) = source_id else {
            return Err("Tool call is not a running cancellable tool call".to_owned());
        };

        self.emit_info("tool call cancellation request");
        if suppress_background_completion_prompt
            && let Some(owner) = self.wait_owner_for_call(target_call_id)
        {
            self.suppress_background_completion_prompt(&owner, target_call_id.clone());
        }
        self.cancel_delegate_side_conversation(target_call_id);
        let result = tau_proto::StartAgentResult {
            query_id: query_id.to_owned(),
            text: String::new(),
            error: Some("Tool call canceled".to_owned()),
        };
        if &source_id == harness_connection_id() {
            self.publish_event(
                Some(crate::harness::harness_connection_id()),
                Event::StartAgentResult(result),
            );
        } else {
            let _ = self.runtime_io.bus.send_to(
                &source_id,
                None,
                HarnessOutputMessage::deliver(Event::StartAgentResult(result)),
            );
        }
        Ok(())
    }
}
