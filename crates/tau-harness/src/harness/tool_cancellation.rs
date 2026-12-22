//! Cooperative cancellation deadlines owned exclusively by the live harness.

use super::*;

/// Largest accepted whole-second cancellation delay (one year).
pub(crate) const MAX_CANCELLATION_TIMEOUT: u64 = 31_536_000;

/// Live deadline and irreversible effective-request state for one invocation.
pub(super) struct ToolCancellationSchedule {
    /// Scope authorized at admission, independent of the cancel caller's
    /// lifetime.
    owner: AgentId,
    /// Only authenticated VM handles may target nested work.
    child: bool,
    /// Last accepted replacement revision.
    revision: u64,
    /// None means the effective request has already been submitted.
    deadline: Option<Instant>,
    /// Expiry waits for this accepted generation's informational publication.
    information_committed: bool,
    /// Original cancellation call for content-free observation correlation.
    cancel_call: Option<tau_proto::ToolCallRef>,
}

/// Internal cancel call awaiting the informational event's commit.
pub(super) struct CancellationCompletion {
    /// Whether the caller proved ownership via a local handle.
    child: bool,
    /// Agent that owns the cancel invocation and its target.
    owner: AgentId,
    /// Internal cancel invocation whose success must follow acceptance.
    call_id: ToolCallId,
    /// Model-visible cancel tool name.
    name: ToolName,
    /// Declared tool type for the canonical result.
    tool_type: ToolType,
}

/// Process-local schedule and publication custody. Nothing is replayed.
#[derive(Default)]
pub(super) struct ToolCancellationRuntime {
    /// Monotonic identity prevents stale publications from replacing newer
    /// work.
    next_revision: u64,
    /// Pin admissions to the same clock tick for tied-deadline tests.
    #[cfg(test)]
    pub(super) fixed_acceptance_time: Option<Instant>,
    /// One current schedule per target; replacement never accumulates timers.
    schedules: HashMap<ToolCallId, ToolCancellationSchedule>,
    /// Informational publications still awaiting their ordinary commit.
    updates: HashMap<u64, Option<CancellationCompletion>>,
}

impl Harness {
    /// Submit an internal cancel invocation, completing it only after
    /// acceptance.
    pub(crate) fn schedule_tool_cancellation_for(
        &mut self,
        owner: &AgentId,
        call: &crate::AgentToolCall,
        name: ToolName,
        target: ToolCallId,
        timeout: u64,
    ) -> Result<(), String> {
        let child = self.live_exec_internal_owner(&call.id, "cancel") == Some(owner)
            && self
                .runtime_io
                .codemode
                .cancel_targets_child(&call.id, &target)?;
        self.enqueue_tool_cancellation(
            owner,
            call.call_ref,
            target,
            timeout,
            Some(CancellationCompletion {
                child,
                owner: owner.clone(),
                call_id: call.id.clone(),
                name,
                tool_type: call.tool_type,
            }),
        )
    }

    /// Validate exact live ownership and capability without leaking foreign
    /// IDs.
    fn validate_tool_cancellation(
        &self,
        owner: &AgentId,
        target: &ToolCallId,
        child: bool,
    ) -> Result<(), String> {
        let runtime = &self.tool_routing.tool_runtime;
        if child {
            if !runtime.exec_inner_calls.contains_key(target)
                || runtime.peer_internal_tool_agents.get(target) != Some(owner)
            {
                return Err("unknown-tool-call".into());
            }
        } else if runtime.tool_agents.get(target) != Some(owner) {
            return Err(if runtime
                .tombstones
                .completed_by_agent
                .get(owner)
                .is_some_and(|calls| calls.contains(target))
            {
                "tool-already-completed"
            } else {
                "unknown-tool-call"
            }
            .to_owned());
        }
        let tool = runtime
            .pending_tools
            .get(target)
            .ok_or("unknown-tool-call")?;
        if !tool.cancellable {
            return Err("tool-not-cancellable".to_owned());
        }
        if runtime.terminal_report_receipts.contains_key(target)
            || runtime.retained_terminals.contains_key(target)
        {
            return Err("tool-already-completed".to_owned());
        }
        if runtime
            .cancellation
            .schedules
            .get(target)
            .is_some_and(|schedule| schedule.deadline.is_none())
        {
            return Err("cancellation-already-requested".to_owned());
        }
        Ok(())
    }

    /// Enqueue one protected informative fact through ordinary publication.
    pub(super) fn enqueue_tool_cancellation(
        &mut self,
        owner: &AgentId,
        cancel_call: Option<tau_proto::ToolCallRef>,
        target: ToolCallId,
        timeout: u64,
        completion: Option<CancellationCompletion>,
    ) -> Result<(), String> {
        let child = completion.as_ref().is_some_and(|c| c.child);
        self.validate_tool_cancellation(owner, &target, child)?;
        if MAX_CANCELLATION_TIMEOUT < timeout {
            return Err("cancellation-timeout-out-of-range".to_owned());
        }
        let now = Instant::now();
        #[cfg(test)]
        let now = self
            .tool_routing
            .tool_runtime
            .cancellation
            .fixed_acceptance_time
            .unwrap_or(now);
        let deadline = now
            .checked_add(Duration::from_secs(timeout))
            .ok_or("cancellation-timeout-out-of-range")?;
        let runtime = &mut self.tool_routing.tool_runtime.cancellation;
        let revision = runtime
            .next_revision
            .checked_add(1)
            .ok_or("cancellation-revision-exhausted")?;
        runtime.next_revision = revision;
        // Admission happens in the committed cancel invocation's handler.
        // Replace the previous timer now, but never emit its effective request
        // until the corresponding informational fact has committed.
        runtime.updates.insert(revision, completion);
        runtime.schedules.insert(
            target.clone(),
            ToolCancellationSchedule {
                owner: owner.clone(),
                child,
                revision,
                deadline: Some(deadline),
                information_committed: false,
                cancel_call,
            },
        );
        self.publish_event(
            Some(super::harness_connection_id()),
            Event::ToolCancellationScheduled(tau_proto::ToolCancellationScheduled {
                target_call_id: target,
                revision,
                timeout,
            }),
        );
        Ok(())
    }

    /// Accept only a live locally owned publication; replay cannot arm timers.
    pub(super) fn commit_tool_cancellation_schedule(
        &mut self,
        event: &tau_proto::ToolCancellationScheduled,
    ) {
        let Some(completion) = self
            .tool_routing
            .tool_runtime
            .cancellation
            .updates
            .remove(&event.revision)
        else {
            return;
        };
        // The event records an already accepted update. A later terminal or
        // replacement cannot retroactively reject it or re-arm a stale timer.
        if let Some(schedule) = self
            .tool_routing
            .tool_runtime
            .cancellation
            .schedules
            .get_mut(&event.target_call_id)
            && schedule.revision == event.revision
        {
            schedule.information_committed = true;
        }
        if let Some(completion) = completion
            && self.live_internal_call_owner(&completion.call_id, "cancel")
                == Some(&completion.owner)
        {
            self.finish_harness_owned_tool_with_cbor_result(
                &completion.owner,
                completion.call_id,
                completion.name,
                completion.tool_type,
                tau_proto::CborValue::Map(Vec::new()),
                Some(tau_proto::ToolUseState {
                    args: event.target_call_id.to_string(),
                    status: tau_proto::ToolUseStatus::Success,
                    status_text: "ok".to_owned(),
                    ..Default::default()
                }),
            );
        }
    }

    /// Earliest active cancellation deadline in the central runtime clock.
    pub(super) fn next_tool_cancellation_deadline(&self) -> Option<Instant> {
        self.tool_routing
            .tool_runtime
            .cancellation
            .schedules
            .values()
            .filter(|schedule| schedule.information_committed)
            .filter_map(|schedule| schedule.deadline)
            .min()
    }

    /// Expiry requests cancellation, never terminalizes or forcibly stops work.
    pub(super) fn process_tool_cancellation_deadlines(&mut self, now: Instant) {
        let mut due: Vec<_> = self
            .tool_routing
            .tool_runtime
            .cancellation
            .schedules
            .iter()
            .filter(|(_, schedule)| schedule.information_committed)
            .filter_map(|(target, schedule)| {
                schedule
                    .deadline
                    .filter(|deadline| *deadline <= now)
                    .map(|deadline| (deadline, schedule.revision, target.clone()))
            })
            .collect();
        due.sort();
        for (due_deadline, due_revision, target) in due {
            let Some(schedule) = self
                .tool_routing
                .tool_runtime
                .cancellation
                .schedules
                .get(&target)
            else {
                continue;
            };
            // Publishing an earlier request can synchronously replace a
            // sibling schedule. Only consume the generation we collected.
            if schedule.revision != due_revision || schedule.deadline != Some(due_deadline) {
                continue;
            }
            let owner = schedule.owner.clone();
            if self
                .validate_tool_cancellation(&owner, &target, schedule.child)
                .is_err()
            {
                self.tool_routing
                    .tool_runtime
                    .cancellation
                    .schedules
                    .remove(&target);
                continue;
            }
            let schedule = self
                .tool_routing
                .tool_runtime
                .cancellation
                .schedules
                .get_mut(&target)
                .expect("due schedule exists");
            schedule.deadline = None;
            let cancel_call = schedule.cancel_call;
            if let Some(cancel_call) = cancel_call
                && let Some(target_call) = self.wait_tool_call_ref(&owner, &target)
            {
                let request = tau_proto::ObservationId::random();
                self.tool_routing
                    .tool_runtime
                    .pending_cancellation_observations
                    .entry(target.clone())
                    .or_insert(request);
                self.append_best_effort_observation(
                    &owner,
                    request,
                    Event::AgentToolCancellationRequested(
                        tau_proto::AgentToolCancellationRequested {
                            cancel_call,
                            target_call,
                        },
                    ),
                );
            }
            self.publish_scheduled_tool_cancel_request(target);
        }
    }

    /// Retire the live timer at the same boundary as invocation ownership.
    pub(super) fn clear_tool_cancellation(&mut self, target: &str) {
        self.tool_routing
            .tool_runtime
            .cancellation
            .schedules
            .remove(target);
    }
}
