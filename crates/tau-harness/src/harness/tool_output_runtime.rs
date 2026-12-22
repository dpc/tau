//! Runtime custody of bounded output until its canonical observation commits.

use std::collections::VecDeque;
use std::io;

use super::*;
use crate::agent::PendingMessageWakeSource;

/// Each slot bounds live text, metadata, pending publication and final context.
const MAX_OUTPUT_STREAMS_PER_AGENT: usize = 32;
const MAX_OUTPUT_STREAMS_TOTAL: usize = 64;

/// Fixed wake delay for streams without shell backoff, and the initial shell
/// delay.
const INITIAL_OUTPUT_DELAY: Duration = Duration::from_secs(10);
const MAX_SHELL_OUTPUT_DELAY: Duration = Duration::from_secs(300);

/// Custody of accepted output and foreground closures pending publication or
/// context materialization.
#[derive(Default)]
pub(super) struct ToolOutputRuntime {
    /// Reserved foreground closures, independent of any eventual terminal.
    pub(super) pending_placeholders: HashMap<ToolCallId, PendingPlaceholder>,
    /// Ordered output publication custody for opted-in running tools.
    pub(super) lanes: HashMap<ToolCallId, ToolOutputLane>,
    /// Capture/context slots outlive execution while accepted output is
    /// deferred.
    pub(super) residencies: HashMap<tau_proto::ToolCallRef, AgentId>,
}

/// One opted-in invocation's immutable output publication lane.
#[derive(Default)]
pub(super) struct ToolOutputLane {
    /// Only shell execution lanes increase their delay after a checkpoint
    /// includes output.
    shell_delay: Option<(tau_proto::ToolCallRef, Duration)>,
    /// Reports accepted from this configured invocation, for exact retry
    /// checks.
    reports: Vec<tau_proto::ToolOutputReport>,
    /// Original report receipts, indexed by sequence, retained across retries.
    received_at: Vec<Instant>,
    /// Canonical updates awaiting semantic acceptance, in producer order.
    pending: VecDeque<tau_proto::ToolOutputUpdate>,
    /// Whether the head is inside ordinary publication/interception.
    publishing: bool,
    /// Wake on deferred prefix materialization, without polling capacity.
    parked: bool,
    /// Approved head retained across semantic admission rejection.
    rejected: Option<ApprovedToolPublication>,
    /// UTF-8 payload bytes admitted into this lane.
    bytes: usize,
    /// Terminal held behind earlier output, retaining canonical source
    /// metadata.
    terminal: Option<HeldToolOutputTerminal>,
    /// A terminal report fences later output even before its append commits.
    terminal_started: bool,
}

/// An approved source update or placeholder. Only admission is retried.
pub(super) struct ApprovedToolPublication {
    /// Original protected event, including any custom acknowledgment.
    pub(super) event: Box<Event>,
    /// Original publisher, even after disconnect.
    pub(super) source: Option<tau_proto::ConnectionId>,
}

/// Reservation spans queued, intercepted and capacity-blocked publication.
pub(super) struct PendingPlaceholder {
    /// Agent whose native result aggregate awaits this placeholder.
    pub(super) cid: AgentId,
    /// Present only while waiting for capacity.
    rejected: Option<ApprovedToolPublication>,
    /// Waiting manual request whose acknowledgment outlived its startup scan.
    pub(super) restored_request: Option<ManualCompactionRequestKey>,
    /// First prepared terminal, including for calls without output lanes.
    terminal: Option<HeldToolOutputTerminal>,
}

/// Original publication continuation held behind earlier accepted reports.
struct HeldToolOutputTerminal {
    /// Configured producer whose report initiated publication, if external.
    source: Option<tau_proto::ConnectionId>,
    /// Bounded canonical terminal waiting behind earlier source frames.
    event: Event,
    /// Continuation resumed only after this terminal commits.
    completion: Option<AgentPublishCompletion>,
    /// Whether normal watcher notification accompanies the committed terminal.
    notify_watchers: bool,
}

impl Harness {
    /// Freeze each update's wake delay at publication using the live
    /// invocation's cadence.
    pub(super) fn tool_output_delay(
        &self,
        id: &ToolCallId,
        call: tau_proto::ToolCallRef,
    ) -> Duration {
        self.tool_routing
            .tool_runtime
            .output
            .lanes
            .get(id)
            .and_then(|lane| lane.shell_delay)
            .filter(|(owner, _)| *owner == call)
            .map_or(INITIAL_OUTPUT_DELAY, |(_, delay)| delay)
    }

    /// Advance each shell invocation once per checkpoint that delivered its
    /// partial output.
    pub(super) fn back_off_delivered_shell_output(
        &mut self,
        batches: HashSet<(ToolCallId, tau_proto::ToolCallRef)>,
    ) {
        for (id, call) in batches {
            if let Some((owner, delay)) = self
                .tool_routing
                .tool_runtime
                .output
                .lanes
                .get_mut(&id)
                .and_then(|lane| lane.shell_delay.as_mut())
                && *owner == call
            {
                *delay = (*delay * 2).min(MAX_SHELL_OUTPUT_DELAY);
            }
        }
    }

    /// Native continuation fulfills only its own accepted update wake sources.
    /// Source residency remains until the result aggregate actually
    /// materializes.
    pub(super) fn retire_native_tool_output_wakes(&mut self, call_id: &ToolCallId) {
        let Some(cid) = self.tool_routing.tool_runtime.tool_agents.get(call_id) else {
            return;
        };
        let Some(call) = self.persisted_tool_call_ref(cid, call_id) else {
            return;
        };
        let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) else {
            return;
        };
        let Some(tree) = agent
            .identity
            .agent_id
            .as_deref()
            .and_then(|id| self.session_runtime.agent_store.agent(id))
        else {
            return;
        };
        agent.dispatch.pending_message_wakes.retain(|wake| {
            let PendingMessageWakeSource::ToolOutput {
                durable_event_seq, ..
            } = wake.source
            else {
                return true;
            };
            !tree.tool_output_occurrence_is_native(call, durable_event_seq)
        });
    }

    /// Freeze the carrier before a terminal waits behind accepted reports.
    fn captured_terminal_presentation(
        &mut self,
        call: &ToolCallId,
        presentation: tau_proto::ToolResultPresentation,
        captured: bool,
    ) -> tau_proto::ToolResultPresentation {
        if captured {
            return presentation;
        }
        if self
            .tool_routing
            .tool_runtime
            .tool_turn
            .reserve_foreground_terminal(call)
        {
            tau_proto::ToolResultPresentation::NativeCapturedOutput
        } else {
            tau_proto::ToolResultPresentation::ToolStreamReceipt
        }
    }

    /// Presentation follows the frozen declaration even if execution admission
    /// fails, no frame arrives, or restart repair has no live output lane.
    pub(crate) fn tool_call_streams_output(&self, cid: &AgentId, call: &ToolCallId) -> bool {
        self.persisted_tool_call_ref(cid, call)
            .is_some_and(|reference| {
                self.agent_runtime
                    .agent_registry
                    .agents
                    .get(cid)
                    .and_then(|agent| agent.identity.agent_id.as_deref())
                    .and_then(|agent| self.session_runtime.agent_store.agent(agent))
                    .is_some_and(|tree| tree.tool_output_is_streamed(reference))
            })
    }

    /// Reserve a whole invocation's capture/context allowance before tool
    /// effects.
    pub(super) fn admit_tool_output_stream(
        &mut self,
        cid: &AgentId,
        call: &ToolCallId,
        spec: &tau_proto::ToolSpec,
    ) -> bool {
        self.release_materialized_tool_output(cid);
        if self
            .agent_runtime
            .agent_registry
            .agents
            .values()
            .any(|agent| agent.dispatch.restored_tool_output_debt)
        {
            return false;
        }
        let Some(reference) = self.persisted_tool_call_ref(cid, call) else {
            return false;
        };
        let runtime = &mut self.tool_routing.tool_runtime;
        let owned = runtime
            .output
            .residencies
            .values()
            .filter(|owner| *owner == cid)
            .count();
        if runtime.output.residencies.len() >= MAX_OUTPUT_STREAMS_TOTAL
            || MAX_OUTPUT_STREAMS_PER_AGENT <= owned
            || runtime.output.residencies.contains_key(&reference)
            || runtime.output.lanes.contains_key(call)
        {
            return false;
        }
        runtime.output.residencies.insert(reference, cid.clone());
        runtime.output.lanes.insert(
            call.clone(),
            ToolOutputLane {
                shell_delay: spec
                    .tags
                    .iter()
                    .any(|tag| tag.as_str() == "shell:exec")
                    .then_some((reference, INITIAL_OUTPUT_DELAY)),
                ..Default::default()
            },
        );
        true
    }

    /// Reclaim bounded custody, not historical transcript storage. This runs
    /// after canonical folds that can materialize deferred source occurrences.
    pub(super) fn release_materialized_tool_output(&mut self, cid: &AgentId) {
        let Some(tree) = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| agent.identity.agent_id.as_deref())
            .and_then(|agent| self.session_runtime.agent_store.agent(agent))
        else {
            return;
        };
        self.tool_routing
            .tool_runtime
            .output
            .residencies
            .retain(|call, owner| owner != cid || tree.tool_output_needs_residency(*call));
        if self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .is_some_and(|agent| agent.dispatch.restored_tool_output_debt)
        {
            let debt = tree.pending_tool_output_residencies().next().is_some();
            if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
                agent.dispatch.restored_tool_output_debt = debt;
            }
        }
    }

    /// Restore output custody before terminal repair can dispatch new work.
    pub(super) fn restore_tool_output_residencies(&mut self, session: &SessionId) {
        for cid in self.restored_agent_ids(session) {
            let Some(tree) = self
                .agent_runtime
                .agent_registry
                .agents
                .get(&cid)
                .and_then(|agent| agent.identity.agent_id.as_deref())
                .and_then(|agent| self.session_runtime.agent_store.agent(agent))
            else {
                continue;
            };
            let debt = tree.pending_tool_output_residencies().next().is_some();
            if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
                agent.dispatch.restored_tool_output_debt = debt;
            }
        }
    }

    /// Queue a payload-free activation after canonical append; source capture
    /// stays immediate while partial-output wakeups allow reports to batch.
    pub(super) fn activate_tool_output(
        &mut self,
        update: &tau_proto::ToolOutputUpdate,
        outcome: &tau_core::AgentAppendOutcome,
    ) {
        let Some(cid) = self
            .tool_routing
            .tool_runtime
            .tool_agents
            .get(&update.output.call_id)
            .cloned()
        else {
            return;
        };
        let activation = tau_proto::ObservationId::random();
        let received_at = self
            .tool_routing
            .tool_runtime
            .output
            .lanes
            .get(&update.output.call_id)
            .and_then(|lane| lane.received_at.get(update.output.sequence as usize))
            .copied()
            .unwrap_or_else(Instant::now);
        let source = PendingMessageWakeSource::ToolOutput {
            call: update.call,
            call_id: update.output.call_id.clone(),
            durable_event_seq: outcome.seq,
            terminal: false,
        };
        let delivery_schedule = self
            .message_wake_delivery_schedule(&source, received_at)
            .expect("bounded tool-output delay fits the monotonic clock");
        let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid) else {
            return;
        };
        if agent.dispatch.terminating {
            return;
        }
        if agent
            .dispatch
            .pending_message_wakes
            .iter()
            .any(|wake| wake.source.durable_event_seq() == outcome.seq)
        {
            return;
        }
        agent
            .dispatch
            .pending_message_wakes
            .push_back(crate::agent::PendingMessageWake {
                ui_context_item: None,
                source,
                node_id: outcome.folded_node_id,
                activation_observation: Some(activation),
                source_observation: Some(outcome.observation_id),
                delivery_schedule,
            });
        self.append_activation_queued(
            &cid,
            activation,
            tau_proto::ActivationKind::BackgroundCompletion,
            Some(outcome.observation_id),
            Some(update.call),
        );
        self.process_new_notification_delivery(Instant::now());
    }
    /// Validate the configured generation, route, opt-in, sequence and bounds.
    pub(super) fn process_committed_tool_output_report(
        &mut self,
        peer: &interception::PeerPublicationContext,
        report: &tau_proto::ToolOutputReport,
    ) {
        let Some(extension) = peer.extension.as_ref() else {
            return;
        };
        let current = self
            .extensions
            .entries
            .get(&extension.source)
            .is_some_and(|entry| {
                entry.instance_id == extension.instance_id
                    && entry.name == extension.publisher
                    && matches!(
                        entry.kind,
                        ClientKind::Tool | ClientKind::Core | ClientKind::Provider
                    )
                    && entry.state != ExtensionState::Disconnected
            });
        if !current
            || self
                .tool_routing
                .tool_runtime
                .pending_tool_providers
                .get(&report.call_id)
                != Some(&extension.source)
            || report.text.len() > tau_proto::MAX_TOOL_OUTPUT_CHUNK_BYTES
            || report.sequence >= tau_proto::MAX_TOOL_OUTPUT_UPDATES
        {
            return;
        }
        if self.runtime_io.codemode.observe_ordered_output(report) {
            return;
        }
        self.accept_tool_output(
            report.clone(),
            peer.received_at.unwrap_or_else(Instant::now),
        );
    }

    /// The authenticated live Python callback contributes only its text.
    pub(crate) fn notify_monitor(
        &mut self,
        cid: &AgentId,
        id: &ToolCallId,
        call: Option<tau_proto::ToolCallRef>,
        text: String,
    ) -> bool {
        if call.is_none()
            || self.wait_tool_call_ref(cid, id) != call
            || self.tool_routing.tool_runtime.tool_agents.get(id) != Some(cid)
            || !self.is_running_tool_call(id)
        {
            return false;
        }
        let runtime = &self.tool_routing.tool_runtime;
        let Some(lane) = runtime.output.lanes.get(id) else {
            return false;
        };
        let sequence = lane.reports.len() as u64;
        if sequence >= tau_proto::MAX_TOOL_OUTPUT_UPDATES
            || text.len() > tau_proto::MAX_TOOL_OUTPUT_CHUNK_BYTES
            || text.trim().is_empty()
        {
            return false;
        }
        let report = tau_proto::ToolOutputReport {
            call_id: id.clone(),
            tool_name: ToolName::new(crate::codemode::NAME),
            sequence,
            text,
            omitted_bytes: 0,
        };
        self.accept_tool_output(report, Instant::now())
    }

    /// Share bounded lane admission and terminal ordering with configured
    /// output.
    fn accept_tool_output(
        &mut self,
        mut report: tau_proto::ToolOutputReport,
        received_at: Instant,
    ) -> bool {
        let Some(tool) = self
            .tool_routing
            .tool_runtime
            .pending_tools
            .get(&report.call_id)
        else {
            return false;
        };
        // Display names are invocation metadata, never producer payload
        // authority.
        report.tool_name = tool.name.clone();
        let Some(cid) = self
            .tool_routing
            .tool_runtime
            .tool_agents
            .get(&report.call_id)
            .cloned()
        else {
            return false;
        };
        let Some(call) = self.wait_tool_call_ref(&cid, &report.call_id) else {
            return false;
        };
        let Some(lane) = self
            .tool_routing
            .tool_runtime
            .output
            .lanes
            .get_mut(&report.call_id)
        else {
            return false;
        };
        if report.sequence < lane.reports.len() as u64 {
            // Identical retransmission is idempotent; a conflict never replaces
            // history.
            if lane.reports.get(report.sequence as usize) != Some(&report) {
                tracing::warn!(call_id = %report.call_id, "conflicting tool output sequence");
            }
            return false;
        }
        if report.sequence != lane.reports.len() as u64
            || lane.terminal_started
            || lane.bytes.saturating_add(report.text.len()) > tau_proto::MAX_TOOL_OUTPUT_LIVE_BYTES
            || (report.text.is_empty() && report.omitted_bytes == 0)
        {
            tracing::warn!(call_id = %report.call_id, "tool output sequence or budget rejected");
            return false;
        }
        lane.bytes += report.text.len();
        lane.reports.push(report.clone());
        lane.received_at.push(received_at);
        lane.pending.push_back(tau_proto::ToolOutputUpdate {
            call,
            output: report.clone(),
        });
        self.drive_tool_output_lane(&cid, &report.call_id);
        true
    }

    /// A live call's selected continuation can change during interception or
    /// between admissions. Never resume from the parent of a failed attempt.
    pub(super) fn tool_source_parent(
        &self,
        cid: &AgentId,
        id: &ToolCallId,
    ) -> Option<tau_core::AgentEventParent> {
        let call = self.wait_tool_call_ref(cid, id)?;
        let agent = self.agent_runtime.agent_registry.agents.get(cid)?;
        let tree = self
            .session_runtime
            .agent_store
            .agent(agent.identity.agent_id.as_deref()?)?;
        tree.tool_source_parent(call, id, self.selected_head_for_agent(cid)?)
    }

    /// Remember a blocked continuation even if its producer disconnects.
    pub(super) fn park_tool_output_lane(&mut self, id: &ToolCallId) {
        if let Some(lane) = self.tool_routing.tool_runtime.output.lanes.get_mut(id) {
            lane.parked = true;
        }
    }

    /// Closing an inference or a round can materialize the deferred prefix
    /// without another navigation, producer frame or capacity transition.
    pub(super) fn resume_parked_tool_output(&mut self, cid: &AgentId) {
        let runtime = &self.tool_routing.tool_runtime;
        let calls = runtime
            .output
            .lanes
            .iter()
            .filter(|(id, lane)| lane.parked && runtime.tool_agents.get(*id) == Some(cid))
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        for id in calls {
            if self.tool_source_parent(cid, &id).is_some() {
                let terminal = self
                    .tool_routing
                    .tool_runtime
                    .retained_terminals
                    .contains_key(&id);
                self.drive_tool_output_lane(cid, &id);
                if terminal {
                    self.retry_retained_tool_terminal(cid, id);
                }
            }
        }
    }

    /// Offer only the head; a terminal cannot overtake rejected or parked
    /// output.
    pub(super) fn drive_tool_output_lane(&mut self, cid: &AgentId, call_id: &ToolCallId) {
        if self.tool_source_parent(cid, call_id).is_none() {
            self.park_tool_output_lane(call_id);
            return;
        }
        let Some(lane) = self.tool_routing.tool_runtime.output.lanes.get_mut(call_id) else {
            return;
        };
        lane.parked = false;
        if lane.publishing {
            return;
        }
        if let Some(approved) = lane.rejected.take() {
            lane.publishing = true;
            self.commit_approved_tool_retry(cid, approved);
        } else if let Some(update) = lane.pending.front().cloned() {
            lane.publishing = true;
            self.publish_for_agent(cid, Event::ToolOutputUpdated(update));
        } else if !self
            .tool_routing
            .tool_runtime
            .output
            .pending_placeholders
            .contains_key(call_id)
            && let Some(terminal) = lane.terminal.take()
        {
            self.publish_event_for_agent_with_completion(
                cid,
                terminal.source.as_ref(),
                terminal.event,
                terminal.completion,
                terminal.notify_watchers,
            );
        }
    }

    /// Keep the canonical publication owner on rollback-safe admission failure.
    pub(super) fn retain_rejected_tool_output(
        &mut self,
        event: &Event,
        source: Option<&tau_proto::ConnectionId>,
    ) -> bool {
        let Event::ToolOutputUpdated(update) = event else {
            return false;
        };
        if let Some(lane) = self
            .tool_routing
            .tool_runtime
            .output
            .lanes
            .get_mut(&update.output.call_id)
        {
            lane.publishing = false;
            lane.rejected = Some(ApprovedToolPublication {
                event: Box::new(event.clone()),
                source: source.cloned(),
            });
            return true;
        }
        false
    }

    /// A rejected placeholder stays reserved until its approved event commits.
    pub(super) fn retain_full_placeholder(
        &mut self,
        event: &Event,
        source: Option<&tau_proto::ConnectionId>,
    ) {
        if let Event::ProviderToolResult(result) = event
            && result.kind == ToolResultKind::BackgroundPlaceholder
            && let Some(pending) = self
                .tool_routing
                .tool_runtime
                .output
                .pending_placeholders
                .get_mut(&result.call_id)
        {
            pending.rejected = Some(ApprovedToolPublication {
                event: Box::new(event.clone()),
                source: source.cloned(),
            });
        }
    }

    /// Retry once per wake; a second rejection returns custody to the same
    /// slot.
    pub(super) fn retry_placeholders(&mut self, cid: &AgentId) {
        let ids = self
            .tool_routing
            .tool_runtime
            .output
            .pending_placeholders
            .iter()
            .filter(|(_, p)| &p.cid == cid && p.rejected.is_some())
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        for id in ids {
            if let Some(approved) = self
                .tool_routing
                .tool_runtime
                .output
                .pending_placeholders
                .get_mut(&id)
                .and_then(|p| p.rejected.take())
            {
                self.commit_approved_tool_retry(cid, approved);
            }
        }
    }

    /// Release through ordinary publication so pending output still goes first.
    pub(super) fn release_placeholder(
        &mut self,
        id: &ToolCallId,
    ) -> Option<ManualCompactionRequestKey> {
        let pending = self
            .tool_routing
            .tool_runtime
            .output
            .pending_placeholders
            .remove(id)?;
        if let Some(terminal) = pending.terminal {
            self.publish_event_for_agent_with_completion(
                &pending.cid,
                terminal.source.as_ref(),
                terminal.event,
                terminal.completion,
                terminal.notify_watchers,
            );
        }
        pending.restored_request
    }

    /// Retry retained stream heads through ordinary publication, without tool
    /// effects.
    pub(super) fn retry_tool_outputs(&mut self, cid: &AgentId) {
        let calls: Vec<_> = self
            .tool_routing
            .tool_runtime
            .output
            .lanes
            .keys()
            .filter(|call| self.tool_routing.tool_runtime.tool_agents.get(*call) == Some(cid))
            .cloned()
            .collect();
        for call in calls {
            self.drive_tool_output_lane(cid, &call);
        }
    }

    /// Stamp foreground stream receipts and hold terminals behind accepted
    /// output custody.
    pub(super) fn prepare_tool_output_terminal(
        &mut self,
        cid: &AgentId,
        source: Option<&tau_proto::ConnectionId>,
        event: &mut Event,
        completion: &Option<AgentPublishCompletion>,
        notify_watchers: bool,
    ) -> bool {
        let background = matches!(
            event,
            Event::ToolBackgroundResult(_) | Event::ToolBackgroundError(_)
        );
        let call = match event {
            Event::ProviderToolResult(result)
                if result.kind == ToolResultKind::BackgroundPlaceholder
                    && self
                        .tool_routing
                        .tool_runtime
                        .tool_agents
                        .get(&result.call_id)
                        == Some(cid) =>
            {
                self.tool_routing
                    .tool_runtime
                    .output
                    .pending_placeholders
                    .entry(result.call_id.clone())
                    .or_insert_with(|| PendingPlaceholder {
                        cid: cid.clone(),
                        rejected: None,
                        restored_request: None,
                        terminal: None,
                    });
                return false;
            }
            Event::ProviderToolResult(result) if result.kind == ToolResultKind::Final => {
                if self.tool_call_streams_output(cid, &result.call_id) {
                    result.presentation = self.captured_terminal_presentation(
                        &result.call_id,
                        result.presentation,
                        result.captured_output.is_some(),
                    );
                    capture_result(
                        &mut result.result,
                        &mut result.captured_output,
                        &mut result.display,
                    );
                    result.provider_content.clear();
                }
                &result.call_id
            }
            Event::ProviderToolError(error) => {
                if self.tool_call_streams_output(cid, &error.call_id) {
                    error.presentation = self.captured_terminal_presentation(
                        &error.call_id,
                        error.presentation,
                        error.captured_output.is_some(),
                    );
                    capture_error(
                        tau_proto::ToolBackgroundErrorOutcome::Error,
                        &mut error.message,
                        &mut error.details,
                        &mut error.captured_output,
                        &mut error.display,
                    );
                }
                &error.call_id
            }
            Event::ToolCancelled(cancelled) => {
                if self.tool_call_streams_output(cid, &cancelled.call_id) {
                    cancelled.presentation = self.captured_terminal_presentation(
                        &cancelled.call_id,
                        cancelled.presentation,
                        cancelled.captured_output.is_some(),
                    );
                    capture_cancelled(cancelled);
                }
                &cancelled.call_id
            }
            Event::ToolBackgroundResult(result) => {
                if self.tool_call_streams_output(cid, &result.call_id) {
                    capture_result(
                        &mut result.result,
                        &mut result.captured_output,
                        &mut result.display,
                    );
                }
                &result.call_id
            }
            Event::ToolBackgroundError(error) => {
                if self.tool_call_streams_output(cid, &error.call_id) {
                    capture_error(
                        error.outcome,
                        &mut error.message,
                        &mut error.details,
                        &mut error.captured_output,
                        &mut error.display,
                    );
                }
                &error.call_id
            }
            _ => return false,
        };
        let runtime = &mut self.tool_routing.tool_runtime;
        let mut lane = runtime.output.lanes.get_mut(call);
        if let Some(lane) = &mut lane {
            lane.terminal_started = true;
        }
        let slot = if background
            && let Some(pending) = runtime.output.pending_placeholders.get_mut(call)
        {
            &mut pending.terminal
        } else if let Some(lane) = lane
            && !lane.pending.is_empty()
        {
            &mut lane.terminal
        } else {
            return false;
        };
        if slot.is_none() {
            *slot = Some(HeldToolOutputTerminal {
                source: source.cloned(),
                event: event.clone(),
                completion: completion.clone(),
                notify_watchers,
            });
        }
        true
    }

    /// Include rejected output in existing capacity/frontier retry scheduling.
    pub(super) fn retained_tool_output_agents(&self) -> impl Iterator<Item = AgentId> + '_ {
        self.tool_routing
            .tool_runtime
            .output
            .lanes
            .iter()
            .filter(|(_, lane)| lane.rejected.is_some())
            .filter_map(|(call, _)| {
                self.tool_routing
                    .tool_runtime
                    .tool_agents
                    .get(call)
                    .filter(|cid| self.tool_source_parent(cid, call).is_some())
                    .cloned()
            })
            .chain(
                self.tool_routing
                    .tool_runtime
                    .output
                    .pending_placeholders
                    .values()
                    .filter(|p| p.rejected.is_some())
                    .map(|p| p.cid.clone()),
            )
    }

    /// Canonical acceptance, not report arrival, releases the next stream item.
    pub(super) fn finish_tool_output_update(&mut self, update: &tau_proto::ToolOutputUpdate) {
        let call_id = &update.output.call_id;
        let Some(cid) = self
            .tool_routing
            .tool_runtime
            .tool_agents
            .get(call_id)
            .cloned()
        else {
            return;
        };
        let Some(lane) = self.tool_routing.tool_runtime.output.lanes.get_mut(call_id) else {
            return;
        };
        if lane.pending.front() != Some(update) {
            return;
        }
        lane.pending.pop_front();
        lane.publishing = false;
        self.drive_tool_output_lane(&cid, call_id);
    }
}

/// Preserve available cancellation diagnostics before terminal publication.
pub(super) fn capture_cancelled(cancelled: &mut tau_proto::ToolCancelled) {
    if cancelled.captured_output.is_none() {
        let capture =
            if cancelled.presentation == tau_proto::ToolResultPresentation::NativeCapturedOutput {
                tau_proto::ToolFinalOutput::capture_native
            } else {
                tau_proto::ToolFinalOutput::capture
            };
        cancelled.captured_output = Some(match cancelled.output.take() {
            Some(text) => capture(
                &tau_proto::CborValue::Text(text),
                tau_proto::ProviderToolResultStatus::Cancelled {
                    reason: "tool cancelled",
                },
            ),
            None => capture(
                &tau_proto::CborValue::Null,
                tau_proto::ProviderToolResultStatus::Cancelled {
                    reason: "final capture unavailable",
                },
            ),
        });
    }
    cancelled.output = None;
    bound_terminal_display(&mut cancelled.display);
    ensure_capture_display(
        &mut cancelled.display,
        cancelled.captured_output.as_ref(),
        true,
    );
}

/// Keep coherent process status for trace consumers without retaining arbitrary
/// producer data a second time beside the bounded source capture.
fn process_metadata(value: &CborValue, error: bool) -> CborValue {
    let outcome = if error {
        tau_proto::ShellProcessOutcome::from_error_details(value)
    } else {
        tau_proto::ShellProcessOutcome::from_result(value)
    };
    let Some(outcome) = outcome else {
        return CborValue::Null;
    };
    // Rebuild the terminal metadata from the validated facts so an explicit
    // ToolOutput and a historical map produce the same bounded representation.
    let mut metadata = vec![(
        CborValue::Text("termination_reason".into()),
        CborValue::Text(outcome.termination_reason().as_str().into()),
    )];
    if let Some(code) = outcome.exit_code() {
        metadata.push((
            CborValue::Text("exit_code".into()),
            CborValue::Integer(code.into()),
        ));
    }
    if let Some(signal) = outcome.signal() {
        metadata.push((
            CborValue::Text("signal".into()),
            CborValue::Integer(signal.into()),
        ));
    }
    if outcome.timed_out() {
        metadata.push((CborValue::Text("timed_out".into()), CborValue::Bool(true)));
    }
    CborValue::Map(metadata)
}

fn capture_result(
    result: &mut CborValue,
    captured: &mut Option<tau_proto::ToolFinalOutput>,
    display: &mut Option<tau_proto::ToolUseState>,
) {
    if captured.is_none() {
        *captured = Some(tau_proto::ToolFinalOutput::capture(
            result,
            tau_proto::ProviderToolResultStatus::Success,
        ));
        *result = process_metadata(result, false);
    }
    bound_terminal_display(display);
    ensure_capture_display(display, captured.as_ref(), false);
}

fn capture_error(
    outcome: tau_proto::ToolBackgroundErrorOutcome,
    message: &mut String,
    details: &mut Option<CborValue>,
    captured: &mut Option<tau_proto::ToolFinalOutput>,
    display: &mut Option<tau_proto::ToolUseState>,
) {
    if captured.is_none() {
        *captured = Some(tau_proto::ToolFinalOutput::capture_error(
            outcome,
            message,
            details.as_ref(),
        ));
        *details = details
            .as_ref()
            .map(|value| process_metadata(value, true))
            .filter(|value| *value != CborValue::Null);
        if message.len() > 1024 {
            let mut end = 1000;
            while !message.is_char_boundary(end) {
                end -= 1;
            }
            message.truncate(end);
            message.push_str(" [diagnostic truncated]");
        }
    }
    bound_terminal_display(display);
    ensure_capture_display(display, captured.as_ref(), true);
}

fn ensure_capture_display(
    display: &mut Option<tau_proto::ToolUseState>,
    captured: Option<&tau_proto::ToolFinalOutput>,
    error: bool,
) {
    if display.is_none()
        && let Some(output) = captured
    {
        *display = Some(tau_proto::ToolUseState {
            status: if error {
                tau_proto::ToolUseStatus::Error
            } else {
                tau_proto::ToolUseStatus::Success
            },
            status_text: if error { "failed" } else { "ok" }.to_owned(),
            payload: Some(tau_proto::ToolUsePayload::Text {
                text: output.text.clone(),
            }),
            ..Default::default()
        });
    }
}

/// UI state is a separate bounded snapshot, not a second unbounded source.
fn bound_terminal_display(display: &mut Option<tau_proto::ToolUseState>) {
    /// Remaining encoded allowance for a terminal UI snapshot.
    struct Limit(
        /// Bytes still available to the encoder.
        usize,
    );
    impl std::io::Write for Limit {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self
                .0
                .checked_sub(bytes.len())
                .ok_or_else(|| io::Error::other("display allowance exceeded"))?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    if display
        .as_ref()
        .is_some_and(|state| ciborium::into_writer(state, &mut Limit(8 * 1024)).is_err())
    {
        *display = None;
    }
}
