//! Owns tool invocation, background completion, tool-turn settlement, and loop
//! guards.
//!
//! The provider terminal remains canonical before this runtime settles tool and
//! UI continuations.

use std::fmt::{self, Write as _};

use super::invalid_tool_call::Rejection;
use super::subagents_tool::CompletionNoticeClass;
use super::*;
use crate::agent::{DeliverySchedule, OutputLengthContinuationState};

/// Lower Pi's legacy pair, singleton and JSON-text forms only after
/// validation failed. Both routes must enforce the frozen array schema
/// (including the batch limit) on the combined request.
pub(super) fn pi_edit_arguments(spec: &tau_proto::ToolSpec, args: &CborValue) -> Option<CborValue> {
    if !spec
        .tags
        .iter()
        .any(|tag| tag.as_str() == "shell:edit:replace")
        || spec
            .parameters
            .as_ref()?
            .pointer("/properties/edits/type")?
            .as_str()?
            != "array"
    {
        return None;
    }
    let CborValue::Map(fields) = args else {
        return None;
    };
    let mut request = Vec::new();
    let mut pair = Vec::new();
    let mut entries = None;
    for (key, value) in fields {
        match key.as_text()? {
            "edits" if entries.is_none() => {
                let decoded = match value {
                    CborValue::Text(json) => {
                        tau_proto::json_to_cbor(&serde_json::from_str(json).ok()?)
                    }
                    _ => value.clone(),
                };
                entries = Some(match decoded {
                    CborValue::Map(_) => vec![decoded],
                    CborValue::Array(items) => items,
                    _ => return None,
                });
            }
            "oldText" | "newText" => pair.push((key.clone(), value.clone())),
            "path" => request.push((key.clone(), value.clone())),
            _ => return None,
        }
    }
    let mut edits = entries.unwrap_or_default();
    if !pair.is_empty() {
        edits.push(CborValue::Map(pair));
    }
    request.push((CborValue::Text("edits".into()), CborValue::Array(edits)));
    let args = CborValue::Map(request);
    validate_tool_arguments(spec, &args).ok()?;
    Some(args)
}

/// Whether a FIFO fold had no work, published it, or retained its live owner.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PromptFoldDisposition {
    /// Nothing remained after normal filtering and skill expansion.
    Empty,
    /// Ordered steers now own the completion through normal publication.
    Published,
    /// Discovery owns the FIFO fold and its completion until installation.
    Deferred,
}

/// Which queued entries a fold may claim.
#[derive(Clone, Copy)]
enum PromptFoldScope {
    /// The existing whole-queue policy for unrestricted folds.
    All,
    /// Following entries up to the next independently owned submission.
    OrdinarySuffix,
    /// Native tool continuations can also take a correlated bootstrap.
    ToolContinuation,
}

impl PromptFoldScope {
    fn limit(self, harness: &Harness, cid: &AgentId) -> usize {
        match self {
            Self::All => usize::MAX,
            Self::OrdinarySuffix | Self::ToolContinuation => {
                harness.queued_steer_len(cid, matches!(self, Self::ToolContinuation))
            }
        }
    }
}

/// A live fold intent whose prompts stay in the agent's existing cancellable
/// FIFO.
pub(crate) struct DiscoveryDeferredFold {
    /// Incarnation which owns the queued work; never reused after unload.
    pub(crate) runtime_incarnation: u64,
    /// Exact optional publication continuation, not a fabricated retry event.
    pub(crate) completion: Option<AgentPublishCompletion>,
    /// Retain the same boundary across a paused skill read.
    scope: PromptFoldScope,
    /// A synchronous callback requested another fold after the current FIFO
    /// drain began; process it before releasing the dispatch barrier.
    pub(crate) requested_again: bool,
}

/// Maximum UTF-8 width of one Unicode scalar.
pub(super) const MAX_UTF8_BYTES_PER_SCALAR: usize = 4;

/// Deterministic work performed while streaming one bounded tool-call
/// signature.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct ToolLoopSignatureFormatWork {
    /// Debug-formatted Unicode scalars inspected from the arguments.
    pub(super) formatted_scalars: usize,
    /// UTF-8 bytes inspected from the Debug-formatted arguments.
    pub(super) formatted_bytes: usize,
    /// Output buffers allocated by the formatter.
    pub(super) output_allocations: usize,
}

/// A `fmt` sink that retains at most one bounded Unicode-scalar prefix.
struct ToolLoopSignatureSink {
    /// Final signature buffer, including the unbounded validated tool name.
    output: String,
    /// Argument scalars that may still be retained in `output`.
    remaining_argument_scalars: usize,
    /// Whether the sink observed at least one omitted argument scalar.
    truncated: bool,
    /// Exact bounded work performed through this production sink.
    work: ToolLoopSignatureFormatWork,
}

impl ToolLoopSignatureSink {
    /// Allocate the final signature once, including worst-case UTF-8 prefix
    /// space.
    fn new(tool_name: &ToolName, max_argument_scalars: usize) -> Self {
        let capacity = tool_name
            .as_str()
            .len()
            .saturating_add(1)
            .saturating_add(max_argument_scalars.saturating_mul(MAX_UTF8_BYTES_PER_SCALAR))
            .saturating_add('…'.len_utf8());
        let mut output = String::with_capacity(capacity);
        output.push_str(tool_name.as_str());
        output.push(':');
        Self {
            output,
            remaining_argument_scalars: max_argument_scalars,
            truncated: false,
            work: ToolLoopSignatureFormatWork {
                output_allocations: usize::from(capacity != 0),
                ..ToolLoopSignatureFormatWork::default()
            },
        }
    }

    /// Finish the signature with the existing truncation marker.
    fn finish(mut self) -> (String, ToolLoopSignatureFormatWork) {
        if self.truncated {
            self.output.push('…');
        }
        (self.output, self.work)
    }
}

impl fmt::Write for ToolLoopSignatureSink {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for scalar in text.chars() {
            self.work.formatted_scalars += 1;
            self.work.formatted_bytes += scalar.len_utf8();
            if self.remaining_argument_scalars == 0 {
                self.truncated = true;
                return Err(fmt::Error);
            }
            self.output.push(scalar);
            self.remaining_argument_scalars -= 1;
        }
        Ok(())
    }
}

/// Stream the CBOR Debug representation directly into its bounded final buffer.
pub(super) fn tool_call_loop_signature(
    tool_name: &ToolName,
    arguments: &CborValue,
) -> (String, ToolLoopSignatureFormatWork) {
    let mut sink = ToolLoopSignatureSink::new(tool_name, LOOP_GUARD_TOOL_ARGUMENT_CHARS);
    // `fmt::Error` is the sink's expected early-stop signal after observing the
    // first omitted scalar. Ciborium's valid `Debug` implementation has no
    // independent fallible operation.
    let _ = write!(&mut sink, "{arguments:?}");
    sink.finish()
}

#[cfg(test)]
thread_local! {
    /// Number of requested loop-guard progress resets on this test thread.
    static LOOP_GUARD_PROGRESS_RESET_COUNT: std::cell::Cell<usize> = const {
        std::cell::Cell::new(0)
    };
}

/// Original live receipt, indexed by canonical terminal observation.
pub(super) struct BackgroundReceipt {
    /// Runtime agent that received the terminal.
    pub(super) owner: AgentId,
    /// Display identity used for wait retirement.
    pub(super) call_id: ToolCallId,
    /// Exact declaration, excluding restart repairs from live provenance.
    live_call: Option<tau_proto::ToolCallRef>,
    /// Monotonic origin of delivery advice.
    pub(super) received_at: Instant,
}

/// Exact source authority and runtime preview for one queued completion prompt.
struct BackgroundCompletionPromptSource {
    /// Canonical terminal observation that owns the preview.
    terminal: Option<tau_proto::ObservationId>,
    /// Provider declaration occurrence that owns the preview.
    call: Option<tau_proto::ToolCallRef>,
}

/// Authenticated caller of a runtime-only tool invocation.
pub(super) struct ExecChildOwner {
    /// Provider prompt that declared the outer tool call.
    pub(super) prompt: tau_proto::AgentPromptId,
    /// Outer tool call that admitted the Python child.
    pub(super) parent_call_id: ToolCallId,
    /// Original key supplied to a media helper, for its terminal UI row only.
    pub(super) media_source_key: Option<tau_proto::BlobKey>,
}

/// Runtime-only ownership and coordination state for tool calls in the active
/// session.
///
/// Provider response and publication coordination remain separate because they
/// have independent lifecycles and commit authority. Final shutdown clears
/// live ownership, scheduler state, and same-session completion tombstones
/// explicitly; canonical terminals remove individual calls only after commit.
/// Explicit teardown owns cancellation and terminal publication. Dropping this
/// state revokes pending image I/O, but never publishes terminals or performs
/// semantic settlement.
#[derive(Default)]
pub(crate) struct ToolRuntimeState {
    /// The live agent call whose successful terminal authorizes shutdown.
    pub(super) agent_shutdown_call: Option<ToolCallId>,
    /// One approved tool start parked until capacity returns or its deadline.
    pub(super) retained_start: Option<Box<super::retained_tool_start::RetainedToolStart>>,
    /// Live harness-owned cancellation schedules and publication custody.
    pub(super) cancellation: super::tool_cancellation::ToolCancellationRuntime,
    /// Monotonic reminder progress for live, agent-owned invocations only.
    pub(super) reminders: HashMap<ToolCallId, super::tool_runtime_reminders::ToolRuntimeReminder>,
    /// Synchronous admission errors complete calls while the dispatch loop is
    /// on-stack. Let that loop continue rather than recursively draining a
    /// round.
    draining_invocations: bool,
    /// Publication custody for output lanes and foreground closures.
    pub(super) output: super::tool_output_runtime::ToolOutputRuntime,
    /// Pending prepared-image I/O and its revocable logical owners.
    pub(super) images: super::image_admission::ImageAdmissionRuntime,
    /// Owning transcript agent for every tool call currently in flight.
    pub(crate) tool_agents: HashMap<ToolCallId, AgentId>,
    /// Tool metadata retained while a call awaits its terminal fact.
    pub(crate) pending_tools: HashMap<ToolCallId, PendingTool>,
    /// Envelope identities reserved for canonical tool terminals awaiting
    /// commit.
    pub(super) pending_terminal_observations: HashMap<ToolCallId, PendingTerminalObservation>,
    /// Exact canonical payloads retained independently across admission
    /// failure.
    pub(super) retained_terminals:
        HashMap<ToolCallId, super::retained_tool_terminal::RetainedToolTerminal>,
    /// Wait settlements retained until their canonical terminal commits.
    pub(super) pending_wait_settlements: HashMap<ToolCallId, subagents_tool::PendingWaitSettlement>,
    /// Calls whose committed terminal clears runtime state without advancing a
    /// turn.
    pub(super) post_commit_runtime_only_tool_terminals: HashSet<ToolCallId>,
    /// Exact prompt policy and typed outcome retained until each background
    /// terminal commits.
    pub(super) pending_background_completions: HashMap<ToolCallId, PendingBackgroundCompletion>,
    /// Original terminal receipts for live completion notices, including
    /// generations temporarily suppressed by plural waits. Recovery has no
    /// monotonic receipt and remains immediately ready.
    pub(super) background_completion_receipts: HashMap<tau_proto::ObservationId, BackgroundReceipt>,
    /// First authenticated terminal report receipt while its call is live.
    /// Canonical publication may wait behind interception, images or output.
    pub(super) terminal_report_receipts: HashMap<ToolCallId, Instant>,
    /// First accepted cancellation observation for each live target.
    pub(super) pending_cancellation_observations: HashMap<ToolCallId, tau_proto::ObservationId>,
    /// Ownerless calls admitted from committed configured-peer requests.
    pub(super) peer_tool_requests: HashSet<ToolCallId>,
    /// Runtime-only Python calls and their authenticated outer prompt. Keep
    /// this identity through settlement, even after the outer call retires.
    pub(super) exec_inner_calls: HashMap<ToolCallId, ExecChildOwner>,
    /// Loaded-agent correlation for peer requests routed to internal tools.
    ///
    /// These requests do not own transcript branches, so they must remain
    /// separate from `tool_agents`.
    pub(crate) peer_internal_tool_agents: HashMap<ToolCallId, AgentId>,
    /// First protected foreground terminal in publication for each peer or
    /// exec call. These calls have no journal node to reject a second final.
    pub(super) claimed_peer_terminals: HashSet<ToolCallId>,
    /// Same-session call identities retained after live routing is gone.
    pub(super) tombstones: ToolCallTombstones,
    /// Extension connection currently servicing each in-flight call.
    ///
    /// Cancellation must return to this exact selected provider rather than
    /// resolving the tool registry again after routes change.
    pub(super) pending_tool_providers: HashMap<ToolCallId, tau_proto::ConnectionId>,
    /// Foreground and background tool-round state machine.
    pub(crate) tool_turn: ToolTurnMachine,
    /// Calls whose background terminal suppresses a generic completion prompt.
    pub(super) suppressed_background_completion_prompts: HashSet<(AgentId, ToolCallId)>,
    /// Successful self-compaction results that must count as another loop cycle
    /// rather than generic successful-tool progress when their terminal
    /// commits.
    pub(super) self_compaction_results_without_progress: HashSet<ToolCallId>,
    /// Owning agents for background completions that can outlive a foreground
    /// turn.
    pub(super) background_completion_targets: HashMap<ToolCallId, AgentId>,
}

/// Same-session call identity retained for duplicate checks and late reports.
#[derive(Default)]
pub(super) struct ToolCallTombstones {
    /// Tool calls known to have reached a terminal state in this session.
    ///
    /// This supplies same-session known-id checks after live ownership is gone.
    pub(super) completed_calls: HashSet<ToolCallId>,
    /// Completed calls whose ephemeral owners exclude them from durable debug
    /// logs.
    pub(super) completed_ephemeral_calls: HashSet<ToolCallId>,
    /// Known owning agents for completed calls.
    ///
    /// Internal tools use this retained authority to scope late cancellation
    /// diagnostics to the original conversation.
    pub(super) completed_by_agent: HashMap<AgentId, HashSet<ToolCallId>>,
    /// Session-local debug tombstones, starting at admission. Late reports and
    /// replacement replies can outlive both live routing and the Python VM.
    pub(super) exec_debug_exclusions: HashSet<ToolCallId>,
}

impl ToolRuntimeState {
    /// Remove one wait settlement only when this exact preallocated canonical
    /// terminal committed.
    pub(super) fn take_wait_settlement_for_terminal(
        &mut self,
        call_id: &ToolCallId,
        terminal: tau_proto::ObservationId,
    ) -> Option<subagents_tool::PendingWaitSettlement> {
        self.pending_wait_settlements
            .get(call_id)
            .is_some_and(|settlement| settlement.wait_terminal == Some(terminal))
            .then(|| {
                self.pending_wait_settlements
                    .remove(call_id)
                    .expect("matched wait settlement remains pending")
            })
    }
}

impl Harness {
    /// Drain scheduler-selected tool invocations into harness side effects.
    pub(super) fn drain_pending_tool_invocations(&mut self) -> Result<(), HarnessError> {
        if self.tool_routing.tool_runtime.draining_invocations {
            return Ok(());
        }
        self.tool_routing.tool_runtime.draining_invocations = true;
        let result = self.drain_pending_tool_invocations_inner();
        self.tool_routing.tool_runtime.draining_invocations = false;
        result
    }

    fn drain_pending_tool_invocations_inner(&mut self) -> Result<(), HarnessError> {
        while !self.agent_shutdown_requested() {
            let waits_for_staged_registration = {
                let Some(next) = self.tool_routing.tool_runtime.tool_turn.next_dispatchable()
                else {
                    break;
                };
                self.tool_call_waits_for_staged_registration(
                    &next.conversation_id,
                    &next.invocation.name,
                    self.prompt_coordination
                        .prompt_runtime
                        .tool_call_prompt(&next.invocation.id),
                )
            };
            if waits_for_staged_registration {
                break;
            }
            let Some((
                PendingToolInvocation {
                    conversation_id,
                    invocation,
                    background_support: _,
                    source,
                    turn_categories: _,
                    response_phase,
                },
                foreground_action,
            )) = self
                .tool_routing
                .tool_runtime
                .tool_turn
                .pop_dispatchable(Instant::now())
            else {
                break;
            };
            let call_id = invocation.id.clone();
            if let Some(call) = invocation.call_ref {
                self.record_wait_tool_call_ref(&conversation_id, call_id.clone(), call);
                self.append_best_effort_observation(
                    &conversation_id,
                    tau_proto::ObservationId::random(),
                    Event::AgentToolDispatchObserved(tau_proto::AgentToolDispatchObserved { call }),
                );
            }
            // If dispatch fails synchronously, roll back the in-flight
            // entry so a retry or clean-up is not wedged on a phantom
            // slot.
            if let Err(error) = self.execute_agent_tool_call_from(
                &conversation_id,
                invocation,
                source.as_ref(),
                response_phase,
            ) {
                self.tool_routing
                    .tool_runtime
                    .tool_turn
                    .rollback_dispatch(&call_id);
                return Err(error);
            }
            self.apply_foreground_action(foreground_action);
        }
        Ok(())
    }

    pub(super) fn apply_foreground_action(&mut self, action: ForegroundAction) {
        match action {
            ForegroundAction::None => {}
            ForegroundAction::Background { call_id } => {
                if self
                    .tool_routing
                    .tool_runtime
                    .retained_terminals
                    .contains_key(&call_id)
                    || self.tool_routing.tool_runtime.images.contains(&call_id)
                {
                    return;
                }
                if self
                    .tool_routing
                    .tool_runtime
                    .tool_turn
                    .begin_backgrounding(&call_id)
                {
                    self.observe_tool_backgrounded(&call_id);
                    self.publish_synthetic_background_result(&call_id);
                }
            }
        }
    }

    /// Observe a live background-transition decision before publishing its
    /// foreground placeholder.
    pub(crate) fn observe_tool_backgrounded(&mut self, call_id: &ToolCallId) {
        if let Some(reminder) = self.tool_routing.tool_runtime.reminders.get_mut(call_id) {
            reminder.defer_until_background = false;
        }
        self.leave_cache_refresh_tool_window(call_id.as_str());
        let Some(owner) = self
            .tool_routing
            .tool_runtime
            .tool_agents
            .get(call_id)
            .or_else(|| {
                self.tool_routing
                    .tool_runtime
                    .peer_internal_tool_agents
                    .get(call_id)
            })
            .cloned()
        else {
            return;
        };
        let Some(call) = self.wait_tool_call_ref(&owner, call_id) else {
            return;
        };
        self.append_best_effort_observation(
            &owner,
            tau_proto::ObservationId::random(),
            Event::AgentToolBackgroundedObserved(tau_proto::AgentToolBackgroundedObserved { call }),
        );
    }

    pub(super) fn publish_synthetic_background_result(&mut self, call_id: &ToolCallId) {
        self.publish_synthetic_background_result_inner(call_id, None);
    }

    pub(crate) fn publish_internal_background_placeholder(
        &mut self,
        call_id: &ToolCallId,
        result: CborValue,
    ) {
        let Some(cid) = self
            .tool_routing
            .tool_runtime
            .tool_agents
            .get(call_id)
            .or_else(|| {
                self.tool_routing
                    .tool_runtime
                    .peer_internal_tool_agents
                    .get(call_id)
            })
            .cloned()
        else {
            return;
        };
        let Some(tool) = self
            .tool_routing
            .tool_runtime
            .pending_tools
            .get(call_id)
            .cloned()
        else {
            return;
        };
        let result = ToolResult {
            captured_output: None,
            presentation: Default::default(),
            call_id: call_id.clone(),
            tool_name: tool.name,
            tool_type: tool.tool_type,
            result,
            provider_content: Vec::new(),
            kind: ToolResultKind::BackgroundPlaceholder,
            originator: PromptOriginator::User,

            display: None,
        };
        if self
            .tool_routing
            .tool_runtime
            .peer_internal_tool_agents
            .contains_key(call_id)
        {
            // Peer-internal agent correlation is runtime-only: publish the
            // placeholder without transcript ownership.
            self.publish_event(
                Some(crate::harness::harness_connection_id()),
                Event::ProviderToolResult(result.clone()),
            );
        } else {
            self.publish_for_agent(&cid, Event::ProviderToolResult(result.clone()));
        }
    }

    pub(super) fn publish_synthetic_background_result_inner(
        &mut self,
        call_id: &ToolCallId,
        agent_ids: Option<(&str, &str)>,
    ) {
        let Some(cid) = self
            .tool_routing
            .tool_runtime
            .tool_agents
            .get(call_id)
            .cloned()
        else {
            return;
        };
        let Some(tool) = self
            .tool_routing
            .tool_runtime
            .pending_tools
            .get(call_id)
            .cloned()
        else {
            return;
        };
        let mut output = tau_proto::ToolOutput::new()
            .status("running-in-background")
            .custom_header("tool_call_id", call_id.to_string());
        if let Some((_self_agent_id, sub_agent_id)) = agent_ids {
            output = output.custom_header("sub_agent_id", sub_agent_id);
        }
        if tool.name.as_str() == "exec"
            && let Some((active, vm)) = self.runtime_io.codemode.queued_behind(&cid, call_id)
        {
            output = output
                .status("queued-in-background")
                .custom_header("vm_id", vm)
                .custom_header("active_tool_call_id", active.to_string());
        }
        let result = ToolResult {
            captured_output: None,
            presentation: Default::default(),
            call_id: call_id.clone(),
            tool_name: tool.name,
            tool_type: tool.tool_type,
            result: output.into_cbor().expect("valid background placeholder"),
            provider_content: Vec::new(),
            kind: ToolResultKind::BackgroundPlaceholder,
            originator: PromptOriginator::User,

            display: None,
        };
        self.publish_for_agent(&cid, Event::ProviderToolResult(result.clone()));
    }

    pub(super) fn process_background_deadlines_at(&mut self, now: Instant) {
        self.seal_provisional_tool_rounds_at(now);
    }

    /// Release prepared source before dispatching the next inference. Its
    /// synchronous commit may retire the call, so capture the owner first.
    pub(super) fn on_placeholder_committed(
        &mut self,
        call_id: &ToolCallId,
        newly_backgrounded: bool,
    ) {
        let owner = self
            .tool_routing
            .tool_runtime
            .tool_agents
            .get(call_id)
            .cloned();
        let restored = self.release_placeholder(call_id);
        if !newly_backgrounded {
            if let (Some(cid), Some(key)) = (owner, restored) {
                // With a projected round its normal foreground completion
                // owns continuation. Otherwise resume only this accepted
                // self request, just as startup would after a synchronous ack.
                if self
                    .agent_runtime
                    .agent_registry
                    .agents
                    .get(&cid)
                    .is_some_and(|agent| {
                        matches!(agent.turn.turn_state, AgentTurnState::ToolsRunning { .. })
                    })
                {
                    self.maybe_complete_agent_turn_for(&cid, call_id.as_str());
                    // A nested terminal in release_placeholder can already
                    // have retired the call owner used by post-commit dispatch.
                    self.try_advance_queue();
                } else if self
                    .prompt_coordination
                    .compaction_runtime
                    .accepted_manual_tools
                    .get(&key)
                    .is_some_and(|a| a.request.required_tool_source().resume_inference)
                    && self.manual_request_has_complete_tool_round(&key)
                {
                    self.start_accepted_manual_compaction(&cid, &key);
                }
            }
            return;
        }
        if let Some(cid) = owner.as_ref() {
            self.emit_agent_stats_updated(cid);
        }
        self.drain_pending_tool_invocations_or_report();
        if let Some(cid) = owner {
            self.maybe_complete_agent_turn_for(&cid, call_id.as_str());
            self.repair_closed_foreground_tool_turn(&cid, call_id);
        }
        self.try_advance_queue();
    }

    pub(super) fn drain_pending_tool_invocations_or_report(&mut self) {
        if let Err(error) = self.drain_pending_tool_invocations() {
            self.emit_harness_failure(&format!("queued tool dispatch failed: {error}"));
        }
    }

    pub(super) fn handle_background_tool_result(
        &mut self,
        source_id: &tau_proto::ConnectionId,
        mut result: ToolResult,
    ) {
        // Direct extension reports never grant background image authority.
        result.provider_content.clear();
        self.handle_background_tool_result_inner(
            source_id,
            result,
            BackgroundCompletionPromptMode::QueueAndAdvance,
        );
    }

    pub(super) fn handle_background_tool_result_inner(
        &mut self,
        source_id: &tau_proto::ConnectionId,
        mut result: ToolResult,
        completion_prompt_mode: BackgroundCompletionPromptMode,
    ) {
        let peer_internal = self
            .tool_routing
            .tool_runtime
            .peer_internal_tool_agents
            .contains_key(&result.call_id);
        let Some(cid) = self
            .tool_routing
            .tool_runtime
            .tool_agents
            .get(&result.call_id)
            .or_else(|| {
                self.tool_routing
                    .tool_runtime
                    .peer_internal_tool_agents
                    .get(&result.call_id)
            })
            .cloned()
        else {
            return;
        };
        let call_id = result.call_id.clone();
        if let Some(tool) = self
            .tool_routing
            .tool_runtime
            .pending_tools
            .get(&result.call_id)
        {
            tool.restore_terminal_result_metadata(&mut result);
        }
        let background = ToolBackgroundResult {
            provider_content: result.provider_content,
            captured_output: result.captured_output,
            call_id: result.call_id,
            tool_name: result.tool_name,
            tool_type: result.tool_type,
            result: result.result,
            display: result.display,
            originator: result.originator,
        };
        if !background.provider_content.is_empty()
            && (peer_internal
                || background
                    .provider_content
                    .iter()
                    .any(|part| self.print_target(&cid, &call_id, part.media()).is_err()))
        {
            self.omit_exec_media(
                &cid,
                call_id,
                background.tool_name,
                background.tool_type,
                background.result,
            );
            return;
        }
        if peer_internal {
            // Settle ownerless runtime/wait state without creating transcript
            // or background-completion-prompt ownership.
            self.publish_event(
                Some(source_id),
                Event::ToolBackgroundResult(background.clone()),
            );
            self.record_wait_background_result(&cid, &background, None);
            self.finish_harness_owned_tool_tracking(&call_id);
            return;
        }
        let terminal =
            self.observe_tool_terminal(&cid, &call_id, tau_proto::ToolTerminalCause::Completed);
        self.remember_background_completion_receipt(&cid, &call_id, terminal);
        let pending = PendingBackgroundCompletion {
            mode: completion_prompt_mode,
            terminal,
            terminal_kind: PendingBackgroundTerminalKind::Result,
        };
        if !self.select_background_completion(call_id, pending) {
            return;
        }
        self.publish_for_agent_from(
            &cid,
            Some(source_id),
            Event::ToolBackgroundResult(background),
        );
    }

    pub(super) fn handle_background_tool_error(
        &mut self,
        source: Option<&tau_proto::ConnectionId>,
        error: ToolError,
    ) {
        self.handle_background_tool_error_inner(
            source,
            error,
            BackgroundCompletionPromptMode::QueueAndAdvance,
            tau_proto::ToolTerminalCause::ToolError,
        );
    }

    pub(super) fn handle_background_tool_cancelled(
        &mut self,
        source_id: &tau_proto::ConnectionId,
        mut cancelled: ToolCancelled,
    ) {
        super::tool_output_runtime::capture_cancelled(&mut cancelled);
        let cause = self
            .tool_routing
            .tool_runtime
            .pending_cancellation_observations
            .get(&cancelled.call_id)
            .copied()
            .map_or(tau_proto::ToolTerminalCause::Unknown, |request| {
                tau_proto::ToolTerminalCause::Cancellation { request }
            });
        let error = ToolError {
            captured_output: cancelled.captured_output,
            presentation: Default::default(),
            call_id: cancelled.call_id,
            tool_name: cancelled.tool_name,
            tool_type: cancelled.tool_type,
            message: "Tool cancelled".to_owned(),
            details: None,
            display: cancelled.display,
            originator: PromptOriginator::User,
        };
        self.handle_background_tool_error_with_outcome(
            Some(source_id),
            error,
            BackgroundCompletionPromptMode::QueueAndAdvance,
            cause,
            BackgroundErrorOutcome::Cancelled,
        );
    }
    pub(super) fn handle_background_tool_error_inner(
        &mut self,
        source: Option<&tau_proto::ConnectionId>,
        error: ToolError,
        completion_prompt_mode: BackgroundCompletionPromptMode,
        cause: tau_proto::ToolTerminalCause,
    ) {
        let outcome = if matches!(cause, tau_proto::ToolTerminalCause::Cancellation { .. }) {
            BackgroundErrorOutcome::Cancelled
        } else {
            BackgroundErrorOutcome::Error
        };
        self.handle_background_tool_error_with_outcome(
            source,
            error,
            completion_prompt_mode,
            cause,
            outcome,
        );
    }

    /// Preserve observed cancellation independently of whether its request was
    /// seen by this harness.
    pub(super) fn handle_background_tool_error_with_outcome(
        &mut self,
        source: Option<&tau_proto::ConnectionId>,
        mut error: ToolError,
        completion_prompt_mode: BackgroundCompletionPromptMode,
        cause: tau_proto::ToolTerminalCause,
        error_outcome: BackgroundErrorOutcome,
    ) {
        let peer_internal = self
            .tool_routing
            .tool_runtime
            .peer_internal_tool_agents
            .contains_key(&error.call_id);
        let Some(cid) = self
            .tool_routing
            .tool_runtime
            .tool_agents
            .get(&error.call_id)
            .or_else(|| {
                self.tool_routing
                    .tool_runtime
                    .peer_internal_tool_agents
                    .get(&error.call_id)
            })
            .cloned()
        else {
            return;
        };
        let call_id = error.call_id.clone();
        if let Some(tool) = self
            .tool_routing
            .tool_runtime
            .pending_tools
            .get(&error.call_id)
        {
            error.tool_name = tool.name.clone();
            error.tool_type = tool.tool_type;
        }
        let background = ToolBackgroundError {
            restart_repair: false,
            outcome: error_outcome,
            captured_output: error.captured_output,
            call_id: error.call_id,
            tool_name: error.tool_name,
            tool_type: error.tool_type,
            message: error.message,
            details: error.details,
            display: error.display,
            originator: error.originator,
        };
        if peer_internal {
            // Settle ownerless runtime/wait state without creating transcript
            // or background-completion-prompt ownership.
            self.publish_event(source, Event::ToolBackgroundError(background.clone()));
            self.record_wait_background_error(&cid, &background, None, error_outcome);
            self.finish_harness_owned_tool_tracking(&call_id);
            return;
        }
        let terminal = self.observe_tool_terminal(&cid, &call_id, cause);
        self.remember_background_completion_receipt(&cid, &call_id, terminal);
        let pending = PendingBackgroundCompletion {
            mode: completion_prompt_mode,
            terminal,
            terminal_kind: PendingBackgroundTerminalKind::Error(error_outcome),
        };
        if !self.select_background_completion(call_id, pending) {
            return;
        }
        self.publish_for_agent_from(&cid, source, Event::ToolBackgroundError(background));
    }

    /// A disconnect cannot replace a held or dormant result by publishing a
    /// different payload with the same terminal identity. Only a fresh
    /// classification after a failed append can supersede it.
    fn select_background_completion(
        &mut self,
        id: ToolCallId,
        pending: PendingBackgroundCompletion,
    ) -> bool {
        let completions = &mut self
            .tool_routing
            .tool_runtime
            .pending_background_completions;
        if completions
            .get(&id)
            .is_some_and(|current| current.terminal == pending.terminal)
        {
            return false;
        }
        completions.insert(id, pending);
        true
    }

    /// Apply dependent runtime effects only after a canonical background
    /// terminal has committed.
    pub(super) fn finish_committed_background_completion(
        &mut self,
        cid: &AgentId,
        call_id: &ToolCallId,
        terminal: tau_proto::ObservationId,
        completion_prompt_mode: BackgroundCompletionPromptMode,
        made_progress: bool,
    ) {
        // Recording this terminal can synchronously publish a plural wait and
        // clear its suppression. Do not recreate ownership or a notice for
        // output that publication already consumed.
        let consumed = self.wait_background_terminal_is_consumed(cid, call_id, terminal);
        if !matches!(
            completion_prompt_mode,
            BackgroundCompletionPromptMode::DoNotQueue
                | BackgroundCompletionPromptMode::RestoreWaitOnly
        ) && self
            .tool_routing
            .tool_runtime
            .suppressed_background_completion_prompts
            .contains(&(cid.clone(), call_id.clone()))
        {
            let class = if matches!(
                completion_prompt_mode,
                BackgroundCompletionPromptMode::QueuePassive
            ) {
                CompletionNoticeClass::Passive
            } else {
                CompletionNoticeClass::Activating
            };
            self.record_wait_exact_all_notice_blocked(cid, call_id, class);
        }
        if !consumed
            && !matches!(
                completion_prompt_mode,
                BackgroundCompletionPromptMode::RestoreWaitOnly
            )
        {
            self.tool_routing
                .tool_runtime
                .background_completion_targets
                .insert(call_id.clone(), cid.clone());
        }
        if made_progress
            && !self
                .tool_routing
                .tool_runtime
                .self_compaction_results_without_progress
                .contains(call_id)
        {
            self.reset_loop_guard_for_progress(cid);
        }
        match completion_prompt_mode {
            BackgroundCompletionPromptMode::QueueAndAdvance => {
                if !consumed {
                    self.queue_background_completion_prompt(cid, call_id);
                }
                // Keep the completion prompt queued before draining. If an
                // unblocked queued call closes the tool round,
                // `maybe_complete_agent_turn` can
                // fold this background notification into that follow-up prompt.
                self.drain_pending_tool_invocations_or_report();
            }
            BackgroundCompletionPromptMode::QueueOnly => {
                if !consumed {
                    self.queue_background_completion_prompt_inner(cid, call_id, false);
                }
            }
            BackgroundCompletionPromptMode::QueuePassive => {
                if !consumed {
                    self.queue_passive_background_completion_prompt(cid, call_id);
                }
            }
            BackgroundCompletionPromptMode::DoNotQueue
            | BackgroundCompletionPromptMode::RestoreWaitOnly => {}
        }
        self.clear_tool_call_tracking(call_id.as_str());
        // Recording the terminal can synchronously satisfy a wait before this
        // function installs its routing entry. Do not resurrect consumed work.
        self.retire_consumed_background_completion_targets();
    }

    /// Freeze the first accepted terminal receipt, never debouncing retries.
    fn remember_background_completion_receipt(
        &mut self,
        owner: &AgentId,
        call_id: &ToolCallId,
        terminal: Option<tau_proto::ObservationId>,
    ) {
        if let Some(terminal) = terminal {
            let received_at = self
                .tool_routing
                .tool_runtime
                .terminal_report_receipts
                .get(call_id)
                .copied()
                .unwrap_or_else(Instant::now);
            let live_call = self
                .tool_routing
                .tool_runtime
                .pending_terminal_observations
                .get(call_id)
                .filter(|pending| {
                    pending.observation_id == terminal
                        && !matches!(pending.cause, tau_proto::ToolTerminalCause::RestartRepair)
                })
                .and_then(|_| self.wait_tool_call_ref(owner, call_id));
            self.tool_routing
                .tool_runtime
                .background_completion_receipts
                .entry(terminal)
                .or_insert_with(|| BackgroundReceipt {
                    owner: owner.clone(),
                    call_id: call_id.clone(),
                    live_call,
                    received_at,
                });
        }
    }

    pub(super) fn queue_background_completion_prompt(
        &mut self,
        cid: &AgentId,
        call_id: &ToolCallId,
    ) {
        self.queue_background_completion_prompt_inner(cid, call_id, true);
    }

    #[cfg(test)]
    pub(super) fn queue_background_completion_prompt_without_advancing(
        &mut self,
        cid: &AgentId,
        call_id: &ToolCallId,
    ) {
        self.queue_background_completion_prompt_inner(cid, call_id, false);
    }

    pub(super) fn queue_passive_background_completion_prompt(
        &mut self,
        cid: &AgentId,
        call_id: &ToolCallId,
    ) {
        self.queue_background_completion_prompt_inner_with(
            cid,
            call_id,
            false,
            PendingPrompt::passive_background_completion,
        );
    }

    pub(super) fn queue_background_completion_prompt_inner(
        &mut self,
        cid: &AgentId,
        call_id: &ToolCallId,
        advance_queue: bool,
    ) {
        self.queue_background_completion_prompt_inner_with(
            cid,
            call_id,
            advance_queue,
            PendingPrompt::activating_background_completion,
        );
    }

    pub(super) fn queue_background_completion_prompt_inner_with(
        &mut self,
        cid: &AgentId,
        call_id: &ToolCallId,
        advance_queue: bool,
        make_prompt: impl FnOnce(String) -> PendingPrompt,
    ) {
        self.queue_background_completion_prompt_inner_with_source(
            cid,
            call_id,
            advance_queue,
            BackgroundCompletionPromptSource {
                terminal: self.wait_tool_terminal_observation(cid, call_id),
                call: self.wait_tool_call_ref(cid, call_id),
            },
            make_prompt,
        );
    }

    pub(super) fn queue_background_completion_prompt_with_source(
        &mut self,
        cid: &AgentId,
        call_id: &ToolCallId,
        source_terminal: Option<tau_proto::ObservationId>,
        source_call: Option<tau_proto::ToolCallRef>,
    ) {
        self.queue_background_completion_prompt_inner_with_source(
            cid,
            call_id,
            true,
            BackgroundCompletionPromptSource {
                terminal: source_terminal,
                call: source_call,
            },
            PendingPrompt::activating_background_completion,
        );
    }

    pub(super) fn queue_passive_background_completion_prompt_with_source(
        &mut self,
        cid: &AgentId,
        call_id: &ToolCallId,
        source_terminal: Option<tau_proto::ObservationId>,
        source_call: Option<tau_proto::ToolCallRef>,
    ) {
        self.queue_background_completion_prompt_inner_with_source(
            cid,
            call_id,
            false,
            BackgroundCompletionPromptSource {
                terminal: source_terminal,
                call: source_call,
            },
            PendingPrompt::passive_background_completion,
        );
    }

    fn queue_background_completion_prompt_inner_with_source(
        &mut self,
        cid: &AgentId,
        call_id: &ToolCallId,
        advance_queue: bool,
        source: BackgroundCompletionPromptSource,
        make_prompt: impl FnOnce(String) -> PendingPrompt,
    ) {
        if self
            .tool_routing
            .tool_runtime
            .suppressed_background_completion_prompts
            .contains(&(cid.clone(), call_id.clone()))
        {
            return;
        }
        let prompt = background_completion_prompt(call_id);
        let correlation = BackgroundCompletionCorrelation {
            call_id: call_id.clone(),
            source_call: source.call,
            source_terminal: source.terminal,
        };
        let activation = tau_proto::ObservationId::random();
        let receipt = source.terminal.and_then(|terminal| {
            self.tool_routing
                .tool_runtime
                .background_completion_receipts
                .get(&terminal)
        });
        let live = receipt.is_some_and(|receipt| {
            &receipt.owner == cid
                && &receipt.call_id == call_id
                && source.call.is_some()
                && source.call == receipt.live_call
        });
        let received_at = receipt.map(|receipt| receipt.received_at);
        let schedule = received_at.map(|received_at| {
            DeliverySchedule::advised(
                received_at,
                Some(Duration::from_secs(5)),
                self.config
                    .accepted_harness_settings
                    .notification_delivery
                    .agent_message,
            )
            .expect("fixed completion delay fits the monotonic clock")
            .expect("finite completion delay creates a schedule")
        });
        let has_terminal_source = source.call.is_some_and(|call| {
            self.session_runtime
                .agent_store
                .agent(cid.as_str())
                .is_some_and(|tree| tree.tool_output_has_terminal_source(call))
        });
        let queued = if let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
            if conv
                .dispatch
                .pending_prompts
                .iter()
                .any(|pending| pending.background_completion.as_ref() == Some(&correlation))
            {
                return;
            }
            let mut prompt = make_prompt(prompt);
            if !has_terminal_source {
                // Recovery and legacy control-only terminals may have no
                // retained output. Their completion remains useful information.
                for span in &mut prompt.trusted_internal_spans {
                    span.envelope = Some(tau_proto::SemanticEnvelope::SessionNotice);
                }
            }
            prompt.background_completion = Some(correlation);
            prompt.live_background_completion = live;
            let inference_activation = prompt.creates_inference_activation();
            prompt.activation_observation = inference_activation.then_some(activation);
            if inference_activation {
                prompt.delivery_schedule = schedule;
            }
            conv.dispatch.pending_prompts.push_back(prompt);
            inference_activation
        } else {
            false
        };
        if queued {
            self.append_activation_queued(
                cid,
                activation,
                tau_proto::ActivationKind::BackgroundCompletion,
                source.terminal,
                source.call,
            );
            if received_at.is_none() {
                self.activate_waits_for(cid, activation);
            }
        }
        if advance_queue {
            self.process_new_notification_delivery(Instant::now());
            self.try_advance_queue();
        }
    }

    pub(super) fn queue_existing_passive_background_completion_prompt(
        &mut self,
        cid: &AgentId,
        call_id: &ToolCallId,
    ) {
        self.tool_routing
            .tool_runtime
            .suppressed_background_completion_prompts
            .remove(&(cid.clone(), call_id.clone()));
        if let Some(cid) = self
            .tool_routing
            .tool_runtime
            .background_completion_targets
            .get(call_id)
            .filter(|owner| *owner == cid)
            .cloned()
        {
            self.queue_passive_background_completion_prompt(&cid, call_id);
        }
    }

    pub(super) fn suppress_background_completion_prompt(
        &mut self,
        cid: &AgentId,
        call_id: ToolCallId,
    ) -> Option<CompletionNoticeClass> {
        let current_call = self.wait_tool_call_ref(cid, &call_id);
        let current_terminal = self.wait_tool_terminal_observation(cid, &call_id);
        self.tool_routing
            .tool_runtime
            .suppressed_background_completion_prompts
            .insert((cid.clone(), call_id.clone()));
        let mut removed = None;
        if let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
            conv.dispatch.pending_prompts.retain(|pending| {
                let keep = pending
                    .background_completion
                    .as_ref()
                    .is_none_or(|correlation| {
                        correlation.call_id != call_id
                            || current_call
                                .is_some_and(|call| correlation.source_call != Some(call))
                            || current_terminal.is_some_and(|terminal| {
                                correlation.source_terminal != Some(terminal)
                            })
                    });
                if !keep {
                    removed = Some(if pending.is_passive_background_completion() {
                        CompletionNoticeClass::Passive
                    } else {
                        CompletionNoticeClass::Activating
                    });
                }
                keep
            });
        }
        removed
    }

    pub(super) fn release_background_completion_prompt_suppression(
        &mut self,
        cid: &AgentId,
        call_id: &ToolCallId,
    ) {
        self.tool_routing
            .tool_runtime
            .suppressed_background_completion_prompts
            .remove(&(cid.clone(), call_id.clone()));
    }

    pub(super) fn remove_pending_background_completion_notice(
        &mut self,
        cid: &AgentId,
        call_id: &ToolCallId,
        source_call: Option<tau_proto::ToolCallRef>,
        source_terminal: Option<tau_proto::ObservationId>,
    ) {
        let correlation = BackgroundCompletionCorrelation {
            call_id: call_id.clone(),
            source_call,
            source_terminal,
        };
        if let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
            conv.dispatch
                .pending_prompts
                .retain(|pending| pending.background_completion.as_ref() != Some(&correlation));
        }
    }

    pub(super) fn unsuppress_background_completion_prompt(
        &mut self,
        cid: &AgentId,
        call_id: ToolCallId,
    ) {
        self.tool_routing
            .tool_runtime
            .suppressed_background_completion_prompts
            .remove(&(cid.clone(), call_id.clone()));
        if let Some(cid) = self
            .tool_routing
            .tool_runtime
            .background_completion_targets
            .get(&call_id)
            .filter(|owner| *owner == cid)
            .cloned()
        {
            self.queue_background_completion_prompt(&cid, &call_id);
        }
    }

    /// Close peer calls and retire background work and waits while the runtime
    /// is still installed, including when startup fails after load.
    pub(super) fn retire_tools_before_agent_unload(&mut self, cid: &AgentId) {
        // Terminals can commit inline and synchronize every wait. Retire the
        // clock now, but keep call ownership until cancellation finishes.
        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
            agent.turn.work_status.retire_wait_at(Instant::now());
        }
        // Nested extension work outlives its VM: retain the exact route and
        // capacity charge until the producer settles or disconnects.
        let runtime = &self.tool_routing.tool_runtime;
        let mut peer_internal_calls = runtime
            .peer_internal_tool_agents
            .iter()
            .filter_map(|(call_id, owner)| {
                (owner == cid && !runtime.exec_inner_calls.contains_key(call_id))
                    .then_some(call_id.clone())
            })
            .collect::<Vec<_>>();
        peer_internal_calls.sort();
        for call_id in peer_internal_calls {
            let Some(tool) = self
                .tool_routing
                .tool_runtime
                .pending_tools
                .get(&call_id)
                .cloned()
            else {
                self.clear_tool_call_tracking(call_id.as_str());
                continue;
            };
            self.finish_prebuilt_internal_tool_error(ToolError {
                captured_output: None,
                presentation: Default::default(),
                call_id,
                tool_name: tool.name,
                tool_type: tool.tool_type,
                message: "agent unloaded while peer-requested internal tool was pending".to_owned(),
                details: None,
                display: None,
                originator: PromptOriginator::User,
            });
        }

        let call_ids = self.background_completion_call_ids_for_teardown(cid);
        self.cancel_remaining_tool_calls(
            cid,
            call_ids.into_iter().collect(),
            BackgroundCompletionPromptMode::DoNotQueue,
        );
        self.discard_background_completion_target_before_teardown(cid);
    }

    pub(super) fn discard_background_completion_target_before_teardown(&mut self, cid: &AgentId) {
        // Consumed wait-only receipts may have suppression but no live notice
        // route.
        let runtime = &mut self.tool_routing.tool_runtime;
        runtime
            .suppressed_background_completion_prompts
            .retain(|(owner, _)| owner != cid);
        runtime
            .background_completion_receipts
            .retain(|_, receipt| &receipt.owner != cid);
        for call_id in self.background_completion_call_ids_for_teardown(cid) {
            self.tool_routing
                .tool_runtime
                .background_completion_targets
                .remove(&call_id);
            self.clear_tool_call_tracking(call_id.as_str());
        }
        for call_id in self.discard_wait_owner_before_teardown(cid) {
            // A parked peer terminal still owns correlation and accounting,
            // even though the retiring agent no longer consumes waits.
            if !self
                .tool_routing
                .tool_runtime
                .claimed_peer_terminals
                .contains(&call_id)
                && self.wait_owner_for_call(&call_id).as_ref() == Some(cid)
            {
                self.clear_tool_call_tracking(call_id.as_str());
            }
        }
    }

    pub(super) fn background_completion_call_ids_for_teardown(
        &self,
        cid: &AgentId,
    ) -> HashSet<ToolCallId> {
        let mut call_ids: HashSet<ToolCallId> = self
            .tool_routing
            .tool_runtime
            .tool_turn
            .backgrounded_calls_for(cid)
            .into_iter()
            .filter(|call_id| {
                self.tool_routing
                    .tool_runtime
                    .peer_internal_tool_agents
                    .get(call_id)
                    != Some(cid)
            })
            .collect();
        call_ids.extend(
            self.tool_routing
                .tool_runtime
                .tool_agents
                .iter()
                .filter_map(|(call_id, owner)| {
                    (owner == cid
                        && self
                            .tool_routing
                            .tool_runtime
                            .tool_turn
                            .is_backgrounded(call_id))
                    .then_some(call_id.clone())
                }),
        );
        call_ids.extend(
            self.tool_routing
                .tool_runtime
                .output
                .pending_placeholders
                .iter()
                .filter(|(_, pending)| &pending.cid == cid)
                .map(|(call, _)| call.clone()),
        );
        call_ids.extend(
            self.tool_routing
                .tool_runtime
                .background_completion_targets
                .iter()
                .filter_map(|(call_id, owner)| (owner == cid).then_some(call_id.clone())),
        );
        call_ids
    }

    /// Hook called whenever a tool call has finished (result, error,
    /// synthetic NoProvider error, or inline skill completion). Removes
    /// it from the in-flight set, drains any freshly-eligible queued
    /// calls, and then checks whether the turn is done.
    pub(crate) fn on_tool_call_complete(&mut self, call_id: &str) {
        self.on_tool_call_complete_inner(call_id, true);
    }

    pub(super) fn on_tool_call_complete_inner(&mut self, call_id: &str, drain_queued: bool) {
        let owner = self.finish_tool_call_runtime_state(call_id);
        if drain_queued {
            self.drain_pending_tool_invocations_or_report();
        }
        if let Some(cid) = owner {
            self.maybe_complete_agent_turn_for(&cid, call_id);
        }
        self.try_advance_queue();
    }

    pub(super) fn finish_tool_call_runtime_state(&mut self, call_id: &str) -> Option<AgentId> {
        self.clear_tool_runtime_reminders(call_id);
        let owned: ToolCallId = call_id.to_owned().into();
        self.tool_routing
            .tool_runtime
            .tool_turn
            .mark_complete(&owned);
        // `tool_agents` is still populated here: the call
        // sites clear it *after* this function returns. Decrement
        // the agent's in-flight counter and surface the new
        // state to any UI watching this agent before the
        // mapping is cleared.
        let owner = self
            .tool_routing
            .tool_runtime
            .tool_agents
            .get(call_id)
            .cloned();
        if let Some(cid) = owner.as_ref()
            && let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(cid)
        {
            conv.execution.tools_in_flight = conv.execution.tools_in_flight.saturating_sub(1);
        }
        if let Some(cid) = owner.as_ref() {
            self.emit_agent_stats_updated(cid);
        }
        owner
    }

    /// Bump the per-agent tool counters for a freshly-started
    /// tool call. Emits a generic stats snapshot so watched-agent UI updates
    /// the moment an agent starts a new call rather than waiting for
    /// completion.
    pub(crate) fn bump_tools_started_for(&mut self, cid: &AgentId) {
        if let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
            conv.execution.tools_in_flight = conv.execution.tools_in_flight.saturating_add(1);
            conv.execution.tools_total = conv.execution.tools_total.saturating_add(1);
        }
        self.emit_agent_stats_updated(cid);
    }

    /// Require positive branch evidence; synthetic rounds may lack a node.
    pub(super) fn owner_node_is_off_branch(
        &self,
        cid: &AgentId,
        owner: impl FnOnce(&tau_core::AgentTree) -> Option<tau_core::NodeId>,
    ) -> bool {
        let Some(agent_id) = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| agent.identity.agent_id.as_deref())
        else {
            return false;
        };
        let Some(tree) = self.session_runtime.agent_store.agent(agent_id) else {
            return false;
        };
        owner(tree)
            .zip(self.selected_head_for_agent(cid))
            .is_some_and(|(node, selected)| {
                !tree.is_ancestor_head(tau_proto::AgentHead::Node(node), selected)
            })
    }

    /// Loop accounting runs on every terminal, including partial batches.
    pub(super) fn tool_round_is_off_branch(&self, cid: &AgentId, call_id: &ToolCallId) -> bool {
        self.owner_node_is_off_branch(cid, |tree| {
            tree.terminal_tool_result_node_id(call_id)
                .or_else(|| tree.pending_tool_call_round_node_id(call_id))
        })
    }
    pub(super) fn maybe_complete_agent_turn_for(&mut self, cid: &AgentId, completed_call_id: &str) {
        if self.agent_shutdown_requested() {
            // Leave the journal's continuation obligation for cold restore.
            return;
        }
        if let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(cid)
            && let AgentTurnState::ToolsRunning { remaining_calls } = &mut conv.turn.turn_state
            && remaining_calls.complete(completed_call_id)
        {
            conv.turn.turn_state = AgentTurnState::Idle;
            let off_branch = self.owner_node_is_off_branch(cid, |tree| {
                tree.terminal_tool_result_node_id(&ToolCallId::from(completed_call_id))
            });
            if off_branch {
                if let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
                    conv.turn.work_status.clear_working_reminder();
                }
            } else {
                self.queue_working_reminder_if_needed(cid);
            }
            // Off branch, the outer-turn finish rechecks standalone
            // compaction after settlement, even if publication parks.
            if let Some(pending) = self
                .prompt_coordination
                .compaction_runtime
                .pending_ui_after_wait
                .remove(cid)
                && (pending.inline_only || !off_branch)
            {
                let remains_valid = pending.wait_call_id.as_str() == completed_call_id
                    && pending.session_generation
                        == self.session_runtime.current_session_generation
                    && self
                        .agent_runtime
                        .agent_registry
                        .agents
                        .get(cid)
                        .is_some_and(|agent| {
                            !agent.dispatch.terminating
                                && agent.identity.agent_id.as_deref()
                                    == Some(pending.agent_id.as_str())
                                && matches!(agent.turn.turn_state, AgentTurnState::Idle)
                        });
                if remains_valid {
                    if pending.inline_only {
                        self.start_admitted_manual_compaction(cid);
                    } else {
                        self.try_start_queued_ui_compaction(cid);
                    }
                    return;
                }
                self.try_start_queued_ui_compaction(cid);
            }
            let deferred_request = self
                .agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .and_then(|agent| agent.identity.agent_id.as_deref())
                .and_then(|agent_id| {
                    self.prompt_coordination
                        .compaction_runtime
                        .accepted_manual_tools
                        .iter()
                        .find_map(|(request_id, accepted)| {
                            accepted
                                .request
                                .tool_source()
                                .is_some_and(|source| source.resume_inference)
                                .then_some(())
                                .filter(|_| accepted.request.target_agent_id.as_str() == agent_id)
                                .map(|_| request_id.clone())
                        })
                });
            if let Some(request_id) = deferred_request
                && self.start_accepted_manual_compaction(cid, &request_id)
            {
                // A synchronous rejection falls through. If publication
                // parked, transfer the rest of this round to its reducer.
                if let Some(accepted) = self
                    .prompt_coordination
                    .compaction_runtime
                    .accepted_manual_tools
                    .get_mut(&request_id)
                {
                    accepted.closed_round_waiting = true;
                }
                return;
            }
            self.continue_closed_tool_round(cid, off_branch);
        }
    }

    /// Resume after manual boundary arbitration, including a delayed rejection.
    pub(super) fn continue_closed_tool_round(&mut self, cid: &AgentId, off_branch: bool) {
        self.resolve_materialized_message_wakes(cid);
        if off_branch {
            // Settle the abandoned turn before independent input can
            // start a fresh one on the selected branch.
            self.set_agent_turn_state(cid, AgentTurnState::Idle);
            self.drain_publish_idle_dispatches();
            return;
        }
        let has_ready_message_wake = self.has_ready_message_wake_on_selected_branch(cid);
        if let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(cid)
            && conv.execution.loop_guard.stop_automatic_continuation()
        {
            conv.dispatch
                .pending_prompts
                .retain(|prompt| !prompt.is_loop_guard());
            let kind = self.notification_deadline_kind_for(cid);
            let now = Instant::now();
            if !has_ready_message_wake
                && !self.agent_runtime.agent_registry.agents[cid]
                    .dispatch
                    .pending_prompts
                    .iter()
                    .any(|prompt| prompt.is_runnable_at(kind, now))
            {
                // The temporary Idle above only closes the tool batch.
                // With no continuation left, publish outer-turn settlement.
                self.set_agent_turn_state(cid, AgentTurnState::Idle);
                return;
            }
        }
        self.fold_tool_continuation_input(cid);
        // If folding the steered prompts parked any of them in
        // interception (e.g. an extension intercepting
        // `agent.prompt_steered`), defer the agent dispatch
        // until the whole publish chain drains. Waiting for only
        // one user-message commit is not enough when several
        // steered prompts are queued behind one interceptor.
        self.dispatch_after_tool_boundary(cid);
    }

    /// Repair a stale runtime tool projection after the durable branch and all
    /// live call owners agree that the foreground round has closed.
    ///
    /// The synthetic one-call `ToolsRunning` state is intentional:
    /// [`Harness::maybe_complete_agent_turn_for`] owns the complete
    /// continuation seam, including reminders, compaction, wakes, steers,
    /// and retained publications. Setting `Idle` directly would bypass
    /// those obligations.
    pub(super) fn repair_closed_foreground_tool_turn(
        &mut self,
        cid: &AgentId,
        completed_call_id: &ToolCallId,
    ) -> bool {
        if self.agent_shutdown_requested() {
            return false;
        }
        let projected_running = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .is_some_and(|agent| {
                matches!(agent.turn.turn_state, AgentTurnState::ToolsRunning { .. })
            });
        let live_foreground_call =
            self.tool_routing
                .tool_runtime
                .tool_agents
                .iter()
                .any(|(call_id, owner)| {
                    owner == cid
                        && !self
                            .tool_routing
                            .tool_runtime
                            .tool_turn
                            .is_backgrounded(call_id)
                });
        if !projected_running
            || live_foreground_call
            || self.agent_has_open_foreground_tool_round(cid)
        {
            return false;
        }

        tracing::warn!(
            target: "tau_harness",
            conversation_id = %cid,
            call_id = %completed_call_id,
            "repairing closed foreground tool round left in the runtime projection"
        );
        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
            agent.turn.turn_state = AgentTurnState::ToolsRunning {
                remaining_calls: vec![completed_call_id.clone()].into(),
            };
        }
        self.maybe_complete_agent_turn_for(cid, completed_call_id.as_str());
        true
    }

    /// Fold one pending Working reminder into the complete foreground
    /// tool-round continuation after every parallel terminal has settled.
    pub(super) fn queue_working_reminder_if_needed(&mut self, cid: &AgentId) {
        let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) else {
            return;
        };
        if agent.turn.lifecycle_notification_only_turn
            || agent.execution.loop_guard.stop_automatic_continuation()
        {
            agent.turn.work_status.clear_working_reminder();
            return;
        }
        if !agent.turn.work_status.take_working_reminder() {
            return;
        }
        agent.dispatch.pending_prompts.push_back(
            PendingPrompt::semantic(
                STATUS_REMINDER.to_owned(),
                tau_proto::SemanticEnvelope::StatusReminder,
            )
            .turn_advisory(),
        );
    }

    /// Count only routed extension tools, except housekeeping registrations.
    fn tool_counts_toward_working_reminder(&self, route: &tau_core::ToolRouteReport) -> bool {
        let ToolRouteTarget::Extension(connection_id) = &route.target else {
            return false;
        };
        let registered = route.invoke.tool_name.as_str();
        let unprefixed = self
            .extensions
            .entries
            .get(connection_id)
            .and_then(|entry| entry.tool_prefix.as_ref())
            .and_then(|prefix| registered.strip_prefix(prefix.as_str()))
            .and_then(|suffix| suffix.strip_prefix('_'))
            .unwrap_or(registered);
        !matches!(unprefixed, "timer" | "papercut")
    }

    /// Keep final-gate and repeated-wait accounting independent of the narrower
    /// advisory rule.
    fn note_admitted_tool_for_status(
        &mut self,
        cid: &AgentId,
        visible_name: &ToolName,
        prompt_id: Option<&AgentPromptId>,
        route: &tau_core::ToolRouteReport,
    ) {
        let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) else {
            return;
        };
        if agent.turn.lifecycle_notification_only_turn {
            return;
        }
        let neutral_internal_tool = matches!(visible_name.as_str(), "status" | "wait")
            || (matches!(route.target, ToolRouteTarget::Internal)
                && route.invoke.tool_name.as_str() == "request_attention");
        if !neutral_internal_tool {
            agent.turn.work_status.record_substantive_tool_progress();
        }
        self.note_working_reminder_admission(cid, prompt_id, route);
    }

    /// Direct and nested admissions share a single flag per foreground round.
    pub(super) fn note_working_reminder_admission(
        &mut self,
        cid: &AgentId,
        prompt_id: Option<&AgentPromptId>,
        route: &tau_core::ToolRouteReport,
    ) {
        let counts_toward_reminder = prompt_id.is_some_and(|id| {
            self.prompt_coordination
                .prompt_runtime
                .trailer_prompts
                .status
                .contains(id)
        }) && self.tool_counts_toward_working_reminder(route);
        if counts_toward_reminder
            && let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid)
            && !agent.turn.lifecycle_notification_only_turn
            && agent.turn.outer_turn.active_id().is_some()
        {
            agent.turn.work_status.record_substantive_tool_admission();
        }
    }

    pub(super) fn publish_prompts_as_steered(
        &mut self,
        cid: &AgentId,
        prompts: Vec<PendingPrompt>,
        completion: Option<AgentPublishCompletion>,
    ) {
        let prompt_count = prompts.len();
        let retry_prompts = prompts.clone();
        let ordinary_batch_id = completion.is_none().then(|| {
            self.prompt_coordination
                .prompt_runtime
                .allocate_ordinary_steer_batch_id()
        });
        for (index, prompt) in prompts.into_iter().enumerate() {
            self.promote_lifecycle_notification_turn(cid);
            let agent_id = self
                .agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .and_then(|conv| conv.identity.agent_id.clone())
                .expect("agent has durable id");
            let notify_watchers = prompt.should_notify_watchers();
            let inference_activation = prompt.creates_inference_activation();
            let internal_kind = prompt.internal_kind();
            let event_completion = prompt
                .initial_prompt_correlation
                .clone()
                .map(|correlation| AgentPublishCompletion::InitialPromptSubmission { correlation })
                .or_else(|| {
                    completion.clone().map(|mut completion| {
                        match &mut completion {
                            AgentPublishCompletion::OrdinarySteer {
                                retry_prompts: suffix,
                                resume_suffix_on_commit,
                                ..
                            } => {
                                *suffix = retry_prompts[index..].to_vec();
                                *resume_suffix_on_commit = false;
                            }
                            AgentPublishCompletion::StandaloneContinuation {
                                retry_prompts: suffix,
                                complete_on_commit,
                                ..
                            } => {
                                *suffix = retry_prompts[index..].to_vec();
                                *complete_on_commit = index + 1 == prompt_count;
                            }
                            _ => {}
                        }
                        completion
                    })
                })
                .or_else(|| {
                    Some(AgentPublishCompletion::OrdinarySteer {
                        batch_id: ordinary_batch_id
                            .expect("ordinary publication allocated one batch identity"),
                        retry_prompts: retry_prompts[index..].to_vec(),
                        successor: None,
                        resume_suffix_on_commit: false,
                    })
                });
            let user_response_baseline = prompt.user_response_baseline;
            let tool_prompt = prompt.tool_prompt_provenance();
            let event = Event::AgentPromptSteered(tau_proto::AgentPromptSteered {
                internal_content: prompt.internal_content,
                delayed: false,
                inference_activation,
                submission_source: prompt.submission_source,
                agent_id,
                text: prompt.text,
                trusted_internal_spans: prompt.trusted_internal_spans,
                message_class: prompt.message_class,
                self_compaction_terminal: prompt.self_compaction_terminal,
                internal_kind,
                ctx_id: prompt.ctx_id,
            });
            self.publish_prompt_with_response_baseline(
                cid,
                event,
                event_completion,
                notify_watchers,
                user_response_baseline,
                tool_prompt,
            );
            if self
                .prompt_coordination
                .prompt_runtime
                .pending_publish_completions
                .contains_key(cid)
            {
                break;
            }
        }
    }

    /// Drain any prompts queued on `cid` while the agent was in
    /// flight, and publish a `AgentPromptSteered` event for each. The
    /// folder in `AgentTree::apply_event` appends them as
    /// `UserMessage` entries on this agent's branch, so the
    /// next-round `AgentPromptCreated` (about to be emitted by the
    /// caller) picks them up alongside the tool results without any
    /// extra wiring on the prompt-assembly side.
    ///
    /// Use this only when the caller may claim the whole queue. Native
    /// tool continuations use `fold_tool_continuation_input` instead to
    /// leave independent response owners queued.
    pub(super) fn fold_pending_prompts_as_steered(&mut self, cid: &AgentId) {
        self.fold_pending_prompts_as_steered_with_completion(cid, None);
    }

    pub(super) fn fold_pending_prompts_as_steered_with_completion(
        &mut self,
        cid: &AgentId,
        completion: Option<AgentPublishCompletion>,
    ) -> PromptFoldDisposition {
        self.fold_pending_prompts_with_scope(cid, completion, PromptFoldScope::All)
    }

    /// Fold input whose steering completion preserves any response owner.
    pub(super) fn fold_tool_continuation_input(&mut self, cid: &AgentId) {
        self.fold_pending_prompts_with_scope(cid, None, PromptFoldScope::ToolContinuation);
    }

    /// Fold the eligible suffix only after the selected queued input commits.
    pub(super) fn fold_ordinary_suffix_as_steered(&mut self, cid: &AgentId) {
        self.fold_pending_prompts_with_scope(cid, None, PromptFoldScope::OrdinarySuffix);
    }

    fn fold_pending_prompts_with_scope(
        &mut self,
        cid: &AgentId,
        completion: Option<AgentPublishCompletion>,
        scope: PromptFoldScope,
    ) -> PromptFoldDisposition {
        let limit = scope.limit(self, cid);
        let needs_discovery = !self.agent_context_ready_for(cid)
            && self
                .agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .is_some_and(|agent| {
                    agent
                        .dispatch
                        .pending_prompts
                        .iter()
                        .take(limit)
                        .any(|prompt| prompt.expand_user_skill_on_dispatch)
                });
        let already_deferred = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .is_some_and(|agent| agent.dispatch.discovery_fold_pending);
        if needs_discovery
            || already_deferred
            || self
                .fold_skill_index(cid)
                .is_some_and(|index| index < limit)
        {
            let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) else {
                return PromptFoldDisposition::Empty;
            };
            if !already_deferred {
                self.prompt_coordination
                    .context_discovery
                    .deferred_folds
                    .insert(
                        cid.clone(),
                        DiscoveryDeferredFold {
                            runtime_incarnation: agent.identity.runtime_incarnation,
                            completion,
                            scope,
                            requested_again: false,
                        },
                    );
                agent.dispatch.discovery_fold_pending = true;
            } else {
                let retained = self
                    .prompt_coordination
                    .context_discovery
                    .deferred_folds
                    .get_mut(cid)
                    .expect("deferred fold retains its owner");
                retained.requested_again = true;
                if let Some(completion) = completion {
                    assert!(
                        retained.completion.is_none(),
                        "two completion owners for one deferred FIFO fold"
                    );
                    retained.completion = Some(completion);
                }
            }
            if !already_deferred && !needs_discovery {
                self.resume_discovery_fold(cid);
            }
            return PromptFoldDisposition::Deferred;
        }
        self.fold_ready_prompts_as_steered(cid, completion, scope)
    }

    /// Resume before discovery wakes dispatch, retaining the barrier across any
    /// synchronous preprocessing, publication, and completion callbacks.
    pub(super) fn resume_discovery_fold(&mut self, cid: &AgentId) {
        loop {
            let Some(scope) = self
                .prompt_coordination
                .context_discovery
                .deferred_folds
                .get(cid)
                .map(|retained| retained.scope)
            else {
                return;
            };
            if !self.agent_context_ready_for(cid) {
                return;
            }
            let limit = scope.limit(self, cid);
            if let Some(index) = self.fold_skill_index(cid).filter(|index| *index < limit) {
                match self.reserve_queued_skill(cid, index) {
                    skill_reads::QueuedSkillRead::NotNeeded => {}
                    skill_reads::QueuedSkillRead::Pending => return,
                    skill_reads::QueuedSkillRead::Rejected => continue,
                }
            }
            let Some(mut retained) = self
                .prompt_coordination
                .context_discovery
                .deferred_folds
                .remove(cid)
            else {
                return;
            };
            let current = self
                .agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .is_some_and(|agent| {
                    agent.identity.runtime_incarnation == retained.runtime_incarnation
                        && agent.dispatch.discovery_fold_pending
                });
            if !current {
                return;
            }
            let completion = retained.completion.take();
            retained.requested_again = false;
            // Reentrant no-completion fold requests coalesce into the same
            // owner.
            self.prompt_coordination
                .context_discovery
                .deferred_folds
                .insert(cid.clone(), retained);
            let disposition = self.fold_ready_prompts_as_steered(cid, completion.clone(), scope);
            if disposition == PromptFoldDisposition::Empty
                && let Some(completion) = completion
            {
                let through = self
                    .selected_head_for_agent(cid)
                    .unwrap_or(tau_proto::AgentHead::Root);
                self.complete_agent_publish(cid, completion, through);
            }
            if !self.agent_context_ready_for(cid) {
                return;
            }
            let repeat = self
                .prompt_coordination
                .context_discovery
                .deferred_folds
                .get(cid)
                .is_some_and(|retained| retained.requested_again);
            if repeat {
                continue;
            }
            self.prompt_coordination
                .context_discovery
                .deferred_folds
                .remove(cid);
            if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
                agent.dispatch.discovery_fold_pending = false;
            }
            break;
        }
    }

    /// Perform the existing FIFO fold after its discovery dependency is ready.
    fn fold_ready_prompts_as_steered(
        &mut self,
        cid: &AgentId,
        completion: Option<AgentPublishCompletion>,
        scope: PromptFoldScope,
    ) -> PromptFoldDisposition {
        let limit = scope.limit(self, cid);
        if limit == 0 {
            return PromptFoldDisposition::Empty;
        }
        let pending: Vec<PendingPrompt> = self
            .agent_runtime
            .agent_registry
            .agents
            .get_mut(cid)
            .map(|c| match c.turn.output_length_continuation {
                OutputLengthContinuationState::Planned(_) => {
                    // The exact plan owns the next branch fact. Ordinary inputs
                    // keep their relative FIFO order for a later boundary.
                    c.dispatch
                        .pending_prompts
                        .iter()
                        .position(PendingPrompt::is_output_length_continuation)
                        .and_then(|position| c.dispatch.pending_prompts.remove(position))
                        .into_iter()
                        .collect()
                }
                OutputLengthContinuationState::OwnerReady(_)
                | OutputLengthContinuationState::OwnerPending(_) => Vec::new(),
                _ => {
                    let queue = &mut c.dispatch.pending_prompts;
                    queue.drain(..limit.min(queue.len())).collect()
                }
            })
            .unwrap_or_default();
        self.fold_extracted_prompts_as_steered(cid, pending, completion)
    }

    /// Steer a bounded range of already eligible entries without taking later
    /// arrivals or bypassing the reserved entry that follows the range.
    pub(super) fn fold_ordinary_queue_prefix(
        &mut self,
        cid: &AgentId,
        len: usize,
        completion: Option<AgentPublishCompletion>,
    ) -> PromptFoldDisposition {
        let pending = self
            .agent_runtime
            .agent_registry
            .agents
            .get_mut(cid)
            .map(|agent| {
                let queue = &mut agent.dispatch.pending_prompts;
                queue.drain(..len.min(queue.len())).collect()
            })
            .unwrap_or_default();
        self.fold_extracted_prompts_as_steered(cid, pending, completion)
    }

    fn fold_extracted_prompts_as_steered(
        &mut self,
        cid: &AgentId,
        mut pending: Vec<PendingPrompt>,
        completion: Option<AgentPublishCompletion>,
    ) -> PromptFoldDisposition {
        // These markers request a turn only; their payload is already folded by
        // the canonical incoming fact.
        if pending.iter().any(|prompt| !prompt.is_internal()) {
            self.reset_loop_guard_for_progress(cid);
            pending.retain(|prompt| !prompt.is_loop_guard());
            let restore_prompts = self.take_pending_restore_prompts_for_user_prompt(cid);
            if !restore_prompts.is_empty() {
                let user_prompt_pos = pending
                    .iter()
                    .position(|prompt| !prompt.is_internal())
                    .expect("a non-internal prompt survives loop-guard filtering");
                pending.splice(user_prompt_pos..user_prompt_pos, restore_prompts);
            }
        } else {
            let mut active = Vec::new();
            let mut passive = Vec::new();
            for prompt in pending {
                if prompt.is_passive_background_completion() {
                    passive.push(prompt);
                } else {
                    active.push(prompt);
                }
            }
            if !passive.is_empty()
                && let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(cid)
            {
                for prompt in passive.into_iter().rev() {
                    conv.dispatch.pending_prompts.push_front(prompt);
                }
            }
            pending = active;
        }
        if pending.is_empty() {
            return PromptFoldDisposition::Empty;
        }
        // Successful entries still have queued projections until publication.
        // Rejections therefore skip those predecessors, but not other rejects.
        let mut retained_per_class = [0usize; 2];
        pending.retain_mut(|prompt| {
            let ordinal = &mut retained_per_class[usize::from(prompt.message_class.is_internal())];
            if let Err(error) = self.resolve_pending_user_skill_for_agent(cid, prompt) {
                self.reject_skill_at_class_index(
                    cid,
                    *ordinal,
                    prompt,
                    tau_proto::AgentPromptFailureStage::Preprocessing,
                    &ui_create_agent::bound_create_agent_diagnostic(error),
                );
                false
            } else {
                *ordinal += 1;
                true
            }
        });
        if pending.is_empty() {
            return PromptFoldDisposition::Empty;
        }
        self.materialize_background_completion_notices(&mut pending);
        self.publish_prompts_as_steered(cid, pending, completion);
        PromptFoldDisposition::Published
    }

    /// Completion notices carry control only; canonical terminals already own
    /// the output context. This hook never copies retained recovery payloads.
    pub(super) fn materialize_background_completion_notices(&self, prompts: &mut [PendingPrompt]) {
        for prompt in prompts {
            if let Some(correlation) = &prompt.background_completion {
                prompt.text = background_completion_prompt(&correlation.call_id);
            }
        }
    }

    #[cfg(test)]
    pub(super) fn reject_agent_tool_call_before_dispatch(
        &mut self,
        cid: &AgentId,
        call: &AgentToolCall,
        tool_name: ToolName,
        message: String,
    ) {
        self.reject_agent_tool_call_before_dispatch_inner(
            cid,
            call,
            tool_name,
            (message, None),
            true,
            None,
        );
    }

    pub(super) fn reject_agent_tool_call_before_dispatch_from(
        &mut self,
        cid: &AgentId,
        call: &AgentToolCall,
        tool_name: ToolName,
        error: (String, Option<tau_proto::ToolUseState>),
        source: Option<&tau_proto::ConnectionId>,
    ) {
        self.reject_agent_tool_call_before_dispatch_inner(
            cid, call, tool_name, error, true, source,
        );
    }

    pub(super) fn reject_agent_tool_call_before_dispatch_inner(
        &mut self,
        cid: &AgentId,
        call: &AgentToolCall,
        tool_name: ToolName,
        (message, display): (String, Option<tau_proto::ToolUseState>),
        complete_turn: bool,
        source: Option<&tau_proto::ConnectionId>,
    ) {
        self.remember_tool_call_loop_signature(cid, call);
        let call_id: ToolCallId = call.id.clone();
        self.tool_routing
            .tool_runtime
            .tool_agents
            .insert(call_id.clone(), cid.clone());
        self.bump_tools_started_for(cid);
        if !complete_turn && !self.tool_terminal_has_open_durable_owner(cid, &call_id) {
            self.tool_routing
                .tool_runtime
                .post_commit_runtime_only_tool_terminals
                .insert(call_id.clone());
        }
        self.publish_terminal_tool_error(
            Some(cid),
            source,
            ToolError {
                captured_output: None,
                presentation: Default::default(),
                call_id: call_id.clone(),
                tool_name,
                tool_type: call.tool_type,
                message,
                details: None,
                originator: tau_proto::PromptOriginator::User,

                display,
            },
        );
    }

    pub(super) fn tool_owner_agent_id(&self, cid: &AgentId) -> AgentId {
        self.agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|conv| conv.identity.agent_id.clone())
            .unwrap_or_else(|| cid.clone())
    }

    pub(super) fn tool_owner_originator(&self, cid: &AgentId) -> PromptOriginator {
        self.agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .map(|conv| conv.identity.originator.clone())
            .unwrap_or_default()
    }

    pub(super) fn reset_loop_guard_for_progress(&mut self, cid: &AgentId) {
        #[cfg(test)]
        LOOP_GUARD_PROGRESS_RESET_COUNT.with(|count| count.set(count.get().saturating_add(1)));

        if let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
            conv.execution.loop_guard.reset_for_progress();
            conv.dispatch
                .pending_prompts
                .retain(|prompt| !prompt.is_loop_guard());
        }
    }

    /// Resets the test-thread count of requested loop-guard progress resets.
    #[cfg(test)]
    pub(super) fn reset_loop_guard_progress_reset_count_for_test(&self) {
        LOOP_GUARD_PROGRESS_RESET_COUNT.with(|count| count.set(0));
    }

    /// Returns requested loop-guard progress resets on the current test thread.
    #[cfg(test)]
    pub(super) fn loop_guard_progress_reset_count_for_test(&self) -> usize {
        LOOP_GUARD_PROGRESS_RESET_COUNT.with(|count| count.get())
    }

    pub(super) fn record_loop_signature(
        &mut self,
        cid: &AgentId,
        signature: LoopTurnSignature,
    ) -> Option<LoopGuardTrigger> {
        let conv = self.agent_runtime.agent_registry.agents.get_mut(cid)?;
        let guard = &mut conv.execution.loop_guard;
        guard.push_recent(signature.clone(), LOOP_GUARD_RECENT_LIMIT);

        let trigger = match &signature {
            LoopTurnSignature::AssistantText(text) => {
                let repeated =
                    guard.recent_repeats(&signature, LOOP_GUARD_ASSISTANT_REPEAT_THRESHOLD);
                repeated.then(|| {
                    (
                        format!("assistant:{text}"),
                        "repeated assistant response with no tool action".to_owned(),
                    )
                })
            }
            LoopTurnSignature::SelfCompaction => guard
                .recent_repeats(&signature, LOOP_GUARD_ASSISTANT_REPEAT_THRESHOLD)
                .then(|| {
                    (
                        "self-compaction".to_owned(),
                        "repeated self-compaction without substantive progress".to_owned(),
                    )
                }),
            LoopTurnSignature::ToolFailure(failure) => {
                let repeated =
                    guard.repeated_tool_failure(failure, LOOP_GUARD_TOOL_FAILURE_REPEAT_THRESHOLD);
                if repeated {
                    Some((
                        format!("tool-failure:{failure}"),
                        "repeated identical failing tool call".to_owned(),
                    ))
                } else if guard.consecutive_tool_failures()
                    >= LOOP_GUARD_CONSECUTIVE_FAILURE_THRESHOLD
                {
                    Some((
                        "tool-failure-streak".to_owned(),
                        "several consecutive tool failures without a successful result".to_owned(),
                    ))
                } else {
                    None
                }
            }
        }
        .or_else(|| {
            guard.abab_suffix().map(|(a, b)| {
                (
                    format!("abab:{a:?}:{b:?}"),
                    "repeated A/B/A/B turn pattern".to_owned(),
                )
            })
        })?;

        let (cycle_key, reason) = trigger;
        Some(LoopGuardTrigger { cycle_key, reason })
    }

    pub(super) fn handle_loop_guard_trigger(
        &mut self,
        cid: &AgentId,
        cycle_key: String,
        reason: String,
    ) {
        let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(cid) else {
            return;
        };
        if let Some(state) = conv.execution.loop_guard.cycle_state(&cycle_key) {
            match state {
                LoopCycleState::BreakerPending => return,
                LoopCycleState::BreakerDispatched => {
                    conv.execution.loop_guard.mark_cycle_blocked(&cycle_key);
                    self.emit_notice(
                        tau_proto::notice_kind::HARNESS_INTERNAL_WARNING,
                        tau_proto::NoticeLevel::Warning,
                        tau_proto::NoticePurpose::Alert,
                        &format!(
                            "Loop guard stopped automatic continuation for agent `{cid}` after repeated cycle: {reason}."
                        ),
                    );
                }
                LoopCycleState::Blocked => {}
            }
            return;
        }

        let pivot = conv
            .execution
            .loop_guard
            .remember_cycle_pending(cycle_key, LOOP_GUARD_CYCLE_LIMIT);
        let activation = *pivot;
        let prompt = PendingPrompt::loop_guard(loop_guard_pivot_prompt(&reason), pivot);
        conv.dispatch.pending_prompts.push_back(prompt);
        self.append_activation_queued(
            cid,
            activation,
            tau_proto::ActivationKind::LoopGuard,
            None,
            None,
        );
        self.activate_waits_for(cid, activation);
    }

    #[cfg(test)]
    pub(super) fn mark_queued_pivot_dispatched(&mut self, cid: &AgentId) {
        let agent = self
            .agent_runtime
            .agent_registry
            .agents
            .get_mut(cid)
            .expect("agent");
        let pivot = agent
            .dispatch
            .pending_prompts
            .iter()
            .find_map(PendingPrompt::pivot)
            .expect("pivot");
        agent.execution.loop_guard.mark_breaker_dispatched(pivot);
    }

    pub(super) fn remember_tool_call_loop_signature(
        &mut self,
        cid: &AgentId,
        call: &AgentToolCall,
    ) {
        let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(cid) else {
            return;
        };
        let (signature, _) = tool_call_loop_signature(&call.name, &call.arguments);
        conv.execution
            .loop_guard
            .push_tool_call_signature(call.id.clone(), signature);
    }

    pub(super) fn take_tool_call_loop_signature(
        &mut self,
        cid: &AgentId,
        call_id: &ToolCallId,
    ) -> Option<String> {
        self.agent_runtime
            .agent_registry
            .agents
            .get_mut(cid)?
            .execution
            .loop_guard
            .take_tool_call_signature(call_id)
    }

    pub(super) fn record_assistant_loop_signature(&mut self, cid: &AgentId, text: Option<&str>) {
        let Some(signature_text) = text.and_then(normalize_loop_text) else {
            return;
        };
        if let Some(trigger) =
            self.record_loop_signature(cid, LoopTurnSignature::AssistantText(signature_text))
        {
            self.handle_loop_guard_trigger(cid, trigger.cycle_key, trigger.reason);
        }
    }

    /// Count one committed self-compaction result as a loop cycle without
    /// treating its transcript replacement as substantive progress.
    pub(super) fn record_self_compaction_loop_signature(&mut self, cid: &AgentId) {
        if let Some(trigger) = self.record_loop_signature(cid, LoopTurnSignature::SelfCompaction) {
            self.handle_loop_guard_trigger(cid, trigger.cycle_key, trigger.reason);
        }
    }

    #[cfg(test)]
    pub(super) fn record_tool_failure_loop_signature(&mut self, cid: &AgentId, error: &ToolError) {
        self.record_settled_tool_failure(cid, error, None);
    }

    /// Consume the call signature before cleanup, or use the signature
    /// captured at early teardown for runtime-only terminals.
    pub(super) fn record_settled_tool_failure(
        &mut self,
        cid: &AgentId,
        error: &ToolError,
        early_signature: Option<String>,
    ) {
        let call_signature = early_signature
            .or_else(|| self.take_tool_call_loop_signature(cid, &error.call_id))
            .unwrap_or_else(|| format!("{}:<arguments unavailable>", error.tool_name));
        // Even an incomplete parallel round can otherwise queue a pivot
        // on a newly selected branch before the last terminal settles.
        if self.tool_round_is_off_branch(cid, &error.call_id) {
            return;
        }
        let failure = format!(
            "{call_signature}:{}",
            bounded_loop_text(&error.message, LOOP_GUARD_TOOL_ERROR_CHARS)
        );
        if let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
            conv.execution
                .loop_guard
                .push_tool_failure(failure.clone(), LOOP_GUARD_RECENT_LIMIT);
        }
        if let Some(trigger) =
            self.record_loop_signature(cid, LoopTurnSignature::ToolFailure(failure))
        {
            self.handle_loop_guard_trigger(cid, trigger.cycle_key, trigger.reason);
        }
    }

    #[cfg(test)]
    pub(super) fn execute_agent_tool_call(
        &mut self,
        cid: &AgentId,
        call: &AgentToolCall,
    ) -> Result<(), HarnessError> {
        self.execute_agent_tool_call_from(cid, call.clone(), None, None)
    }

    pub(super) fn execute_agent_tool_call_from(
        &mut self,
        cid: &AgentId,
        call: AgentToolCall,
        source: Option<&tau_proto::ConnectionId>,
        response_phase: Option<tau_proto::ToolResponsePhase>,
    ) -> Result<(), HarnessError> {
        #[cfg(test)]
        crate::tool_turn::record_pending_tool_execution(&call);
        let tool_name = call.name.clone();
        let role_name = self.role_name_for_agent_id(cid).to_owned();

        let prompt_id = self
            .prompt_coordination
            .prompt_runtime
            .tool_call_prompt(&call.id)
            .cloned();
        let prompt_tool_spec = prompt_id.as_ref().map(|prompt_id| {
            self.resolve_enabled_tool_spec_for_prompt(&tool_name, prompt_id)
                .cloned()
        });
        let current_role_tool_spec = || self.resolve_enabled_tool_spec_for_agent(&tool_name, cid);
        let resolved_spec = prompt_tool_spec.unwrap_or_else(current_role_tool_spec);
        let identity_denied = resolved_spec
            .as_ref()
            .is_some_and(|spec| !self.tool_identity_is_authorized(&spec.name, Some(cid)));
        let Some(tool_spec) = resolved_spec.filter(|_| !identity_denied) else {
            if !identity_denied {
                self.observe_invalid_call(
                    cid,
                    &call.id,
                    call.call_ref,
                    Rejection::OuterLookup(&tool_name),
                );
            }
            let message = if identity_denied {
                format!("Tool `{tool_name}` is restricted to the available canonical session main.")
            } else if prompt_id.is_some() && self.has_registered_tool_name(&tool_name) {
                prompt_snapshot_tool_error_message(&tool_name)
            } else if self.has_registered_tool_name(&tool_name) {
                disabled_tool_error_message(&tool_name)
            } else {
                let suggestion = match &prompt_id {
                    Some(prompt) => self.nearest_enabled_tool_name_for_prompt(&tool_name, prompt),
                    None => self.nearest_enabled_tool_name_for_role(&tool_name, &role_name),
                };
                unavailable_tool_error_message_with_suggestion(&tool_name, suggestion)
            };
            self.remember_tool_call_loop_signature(cid, &call);
            let call_id: ToolCallId = call.id.clone();
            let owner_agent_id = self.tool_owner_agent_id(cid);
            let owner_originator = self.tool_owner_originator(cid);
            self.tool_routing
                .tool_runtime
                .tool_agents
                .insert(call_id.clone(), cid.clone());
            self.tool_routing.tool_runtime.pending_tools.insert(
                call_id.clone(),
                PendingTool {
                    cancellable: false,
                    name: tool_name.clone(),
                    internal_name: tool_name.clone(),
                    tool_type: call.tool_type,
                    provider_media: None,
                    image_storage: Default::default(),
                },
            );
            self.bump_tools_started_for(cid);
            self.record_wait_tool_request(&call_id);
            self.start_tool_runtime_reminders(&call_id, Instant::now());
            let request = ToolRequest {
                call_id: call_id.clone(),
                tool_name: tool_name.clone(),
                tool_type: call.tool_type,
                arguments: call.arguments,
                agent_id: owner_agent_id,
                originator: owner_originator.clone(),
            };
            self.publish_for_agent_from(cid, source, Event::ToolRequest(request));
            self.publish_terminal_tool_error(
                Some(cid),
                source,
                ToolError {
                    captured_output: None,
                    presentation: Default::default(),
                    call_id: call_id.clone(),
                    tool_name,
                    tool_type: call.tool_type,
                    message,
                    details: None,
                    originator: owner_originator,

                    display: None,
                },
            );
            return Ok(());
        };
        let tool_spec = &tool_spec;
        let internal_tool_name = tool_spec.name.clone();
        let visible_tool_name = self.tool_model_visible_name(tool_spec).clone();
        // Match the declaration sent to the model, including raw exec
        // adaptation. Schema repair must never turn a custom input into a
        // function call.
        if call.tool_type != tool_spec.tool_type {
            let message = format!(
                "wrong call type for tool `{visible_tool_name}`: expected {:?}, got {:?}",
                tool_spec.tool_type, call.tool_type
            );
            self.reject_agent_tool_call_before_dispatch_from(
                cid,
                &call,
                visible_tool_name,
                (message, None),
                source,
            );
            return Ok(());
        }
        let provider_media = tool_spec.provider_media();
        let streams_output = self.tool_call_streams_output(cid, &call.id);
        let mut repaired_arguments = None;
        let provider = self
            .tool_routing
            .registry
            .resolve_provider(&internal_tool_name);
        let internal =
            provider.is_some_and(|provider| provider.kind == tau_core::ToolProviderKind::Internal);
        let is_internal_wait = internal_tool_name.as_str()
            == path_crate_harness::subagents_tool::WAIT_TOOL_NAME
            && internal;
        if provider.is_some()
            && let Err(error) = validate_tool_arguments(tool_spec, &call.arguments)
        {
            let native_egress = internal_tool_name.as_str() == "channel_action"
                || (internal_tool_name.as_str() == "message"
                    && tau_proto::cbor_text_field(&call.arguments, "recipient_id")
                        .is_some_and(|id| Self::native_message_address(&id)));
            if let Some(arguments) = pi_edit_arguments(tool_spec, &call.arguments) {
                repaired_arguments = Some(arguments);
            } else if !native_egress
                && let Some(repair) = repair_tool_arguments(tool_spec, &call.arguments)
                && validate_tool_arguments(tool_spec, &repair.arguments).is_ok()
            {
                let repair_summary = repair.render_summary();
                tracing::info!(
                    target: "tau_harness",
                    agent_id = %cid,
                    tool_name = %visible_tool_name,
                    repairs = %repair_summary,
                    "repaired tool arguments after schema validation failure"
                );
                self.emit_notice(
                    tau_proto::notice_kind::HARNESS_NOTICE,
                    tau_proto::NoticeLevel::Info,
                    tau_proto::NoticePurpose::Diagnostic,
                    &format!(
                        "Repaired arguments for tool `{visible_tool_name}` after schema validation failure: {}.",
                        repair_summary
                    ),
                );
                repaired_arguments = Some(repair.arguments);
            } else {
                self.observe_invalid_call(cid, &call.id, call.call_ref, Rejection::OuterSchema);
                let mut message = format!("invalid arguments for tool `{tool_name}`: {error}");
                if let Some(hint) = tool_example_hint(tool_spec, &call.arguments) {
                    let key = (cid.clone(), visible_tool_name.clone(), hint.clone());
                    if self
                        .prompt_coordination
                        .prompt_runtime
                        .shown_tool_failure_examples
                        .insert(key)
                    {
                        message.push_str(&hint);
                    }
                }
                let display = if internal {
                    Self::channel_validation_error_display(&internal_tool_name, &call.arguments)
                        .or_else(|| {
                            crate::message_tool_display::message_validation_error_display(
                                &internal_tool_name,
                                true,
                                &call.arguments,
                            )
                        })
                } else {
                    None
                };
                self.reject_agent_tool_call_before_dispatch_from(
                    cid,
                    &call,
                    visible_tool_name,
                    (message, display),
                    source,
                );
                return Ok(());
            }
        }
        let direct = match self.resolve_direct_message(
            cid,
            prompt_id.as_ref(),
            &internal_tool_name,
            &call.arguments,
        ) {
            Ok(selected) => selected,
            Err(message) => {
                self.reject_agent_tool_call_before_dispatch_from(
                    cid,
                    &call,
                    visible_tool_name,
                    (message.into(), None),
                    source,
                );
                return Ok(());
            }
        };
        let tool_spec = direct.as_ref().map_or(tool_spec, |d| &d.spec);
        let internal_tool_name = tool_spec.name.clone();
        let call_id: ToolCallId = call.id.clone();
        let owner_agent_id = self.tool_owner_agent_id(cid);
        let owner_originator = self.tool_owner_originator(cid);

        if streams_output
            && provider_media.is_none()
            && !self.admit_tool_output_stream(cid, &call_id, tool_spec)
        {
            self.reject_agent_tool_call_before_dispatch_from(
                cid,
                &call,
                visible_tool_name,
                ("Concurrent tool-output capacity is full; wait for a running call before retrying."
                    .to_owned(), None),
                source,
            );
            return Ok(());
        }
        self.remember_tool_call_loop_signature(cid, &call);
        let arguments = repaired_arguments.unwrap_or(call.arguments);
        // Track conversation attribution before publishing the runtime
        // `ToolRequest`; terminal tool facts use this metadata to fold into the
        // owning agent transcript.
        self.tool_routing
            .tool_runtime
            .tool_agents
            .insert(call_id.clone(), cid.clone());
        self.tool_routing.tool_runtime.pending_tools.insert(
            call_id.clone(),
            PendingTool {
                cancellable: tool_spec.cancellable,
                name: visible_tool_name.clone(),
                internal_name: internal_tool_name.clone(),
                tool_type: call.tool_type,
                provider_media,
                image_storage: Default::default(),
            },
        );
        self.bump_tools_started_for(cid);
        self.record_wait_tool_request(&call_id);
        if is_internal_wait {
            // A scheduling wait must not wake itself with an activating
            // reminder.
            self.clear_tool_runtime_reminders(&call_id);
        } else {
            self.start_tool_runtime_reminders(&call_id, Instant::now());
            // Freeze the agent's scheduling preference before publication. An
            // interceptor may hold or replace ToolStarted after dispatch.
            if internal
                && internal_tool_name.as_str() == crate::codemode::NAME
                && let Some(selection) = self.exec_selection(&call_id)
                && let Some(wait) = crate::codemode::quiet_wait(&arguments, selection.interpreter)
            {
                let runtime = &mut self.tool_routing.tool_runtime;
                runtime.tool_turn.set_quiet_fallback(&call_id, wait);
                if let Some(reminder) = runtime.reminders.get_mut(&call_id) {
                    reminder.defer_until_background = true;
                }
            }
        }
        let published_request = ToolRequest {
            call_id: call_id.clone(),
            tool_name: visible_tool_name.clone(),
            tool_type: call.tool_type,
            arguments: arguments.clone(),
            agent_id: owner_agent_id.clone(),
            originator: owner_originator.clone(),
        };
        self.publish_for_agent_from(cid, source, Event::ToolRequest(published_request));
        let request = ToolRequest {
            call_id: call_id.clone(),
            tool_name: internal_tool_name.clone(),
            tool_type: call.tool_type,
            arguments,
            agent_id: owner_agent_id.clone(),
            originator: owner_originator.clone(),
        };

        let registry = &self.tool_routing.registry;
        let route = if let Some(direct) = &direct {
            registry.route_direct_message(
                ToolRequest {
                    tool_name: visible_tool_name.clone(),
                    ..request
                },
                &direct.spec.name,
                &direct.connection,
            )
        } else {
            registry.route_tool_request(request)
        };
        let route = route.and_then(|mut route| {
            route.invoke.invocation_policy.live_handoff = self
                .native_invocation_binding(cid, tool_spec, &route.invoke.arguments)
                .map_err(|()| ToolRouteError::NoProvider {
                    tool_name: internal_tool_name.clone(),
                })?;
            let expected = prompt_id.as_ref().and_then(|prompt_id| {
                self.prompt_coordination
                    .prompt_runtime
                    .tool_routing
                    .backing_tool_connections
                    .get(prompt_id)
                    .and_then(|connections| connections.get(&internal_tool_name))
            });
            let changed = expected.is_some_and(|expected| match &route.target {
                ToolRouteTarget::Internal => expected != crate::harness::harness_connection_id(),
                ToolRouteTarget::Extension(actual) => actual != expected,
            });
            if changed {
                return Err(ToolRouteError::NoProvider {
                    tool_name: internal_tool_name.clone(),
                });
            }
            Ok(route)
        });
        match route {
            Ok(mut route) => {
                if let Some(policy) = prompt_id.as_ref().and_then(|prompt_id| {
                    self.prompt_coordination
                        .prompt_runtime
                        .tool_routing
                        .tool_invocation_policies
                        .get(prompt_id)
                        .and_then(|policies| policies.get(&internal_tool_name))
                }) {
                    let handoff = route.invoke.invocation_policy.live_handoff.take();
                    route.invoke.invocation_policy = policy.clone();
                    route.invoke.invocation_policy.live_handoff = handoff;
                }
                if visible_tool_name.as_str() == "web_search_external"
                    && route
                        .invoke
                        .model_visible_name
                        .as_ref()
                        .unwrap_or(&internal_tool_name)
                        .as_str()
                        == "web_search"
                {
                    route.invoke.model_visible_name = Some(visible_tool_name.clone());
                }
                route.invoke.invocation_policy.response_phase = response_phase.map(Box::new);
                route.invoke.invocation_policy.prepared_image_storage = self
                    .prepared_image_storage_for_tool(cid, &route.target, provider_media.is_some());
                if let Some(pending) = self
                    .tool_routing
                    .tool_runtime
                    .pending_tools
                    .get_mut(&call_id)
                {
                    pending.image_storage = route.invoke.invocation_policy.prepared_image_storage;
                }
                self.note_admitted_tool_for_status(
                    cid,
                    &visible_tool_name,
                    prompt_id.as_ref(),
                    &route,
                );
                let started = route.invoke;
                match route.target {
                    ToolRouteTarget::Internal => {
                        self.publish_for_agent_from(cid, source, Event::ToolStarted(started));
                    }
                    ToolRouteTarget::Extension(provider_connection_id) => {
                        self.ensure_tool_started_subscription(&provider_connection_id);
                        self.tool_routing
                            .tool_runtime
                            .pending_tool_providers
                            .insert(call_id.clone(), provider_connection_id);
                        self.publish_for_agent_from(cid, source, Event::ToolStarted(started));
                    }
                }
            }
            Err(ToolRouteError::NoProvider { tool_name: _ }) => {
                let message = unavailable_tool_error_message(&visible_tool_name);
                self.publish_for_agent_from(
                    cid,
                    source,
                    Event::ToolRejected(ToolRejected {
                        call_id: call_id.clone(),
                        tool_name: visible_tool_name.clone(),
                        tool_type: call.tool_type,
                        message: message.clone(),
                        originator: tau_proto::PromptOriginator::User,
                    }),
                );
                let error = ToolError {
                    captured_output: None,
                    presentation: Default::default(),
                    call_id: call_id.clone(),
                    tool_name: visible_tool_name.clone(),
                    tool_type: call.tool_type,
                    message,
                    details: None,
                    originator: tau_proto::PromptOriginator::User,

                    display: None,
                };
                self.publish_terminal_tool_error(Some(cid), source, error);
            }
            Err(error) => return Err(HarnessError::ToolRoute(error)),
        }

        Ok(())
    }
}
