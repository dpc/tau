//! Ephemeral advisories for tools which are still executing.
//!
//! Dispatch and threshold progress use the live process's monotonic clock.
//! Restart never reconstructs timers: existing recovery terminalizes
//! interrupted tools without redispatch. Only delivered prompts enter
//! transcript history.

use super::*;
use crate::agent::{
    DeliverySchedule, PendingPromptSource, ToolPromptProvenance, ToolRuntimeReminderId,
};

/// Elapsed dispatch thresholds, each also its notice's maximum delivery delay.
const THRESHOLDS: [Duration; 5] = [
    Duration::from_secs(60),
    Duration::from_secs(600),
    Duration::from_secs(1800),
    Duration::from_secs(7200),
    Duration::from_secs(43200),
];

/// One invocation's monotonic, once-per-threshold reminder cursor.
pub(super) struct ToolRuntimeReminder {
    /// An explicit quiet wait must not wake itself. Keep the dispatch anchor
    /// so a handoff can still deliver elapsed reminders.
    pub(super) defer_until_background: bool,
    /// Exact runtime incarnation retained by every notice publication owner.
    generation: tau_proto::ObservationId,
    /// Loaded transcript owner receiving the advisory.
    owner: AgentId,
    /// Tool name visible to that owner at dispatch.
    name: ToolName,
    /// Dispatch cut, never moved by updates or delayed deadline processing.
    started_at: Instant,
    /// First threshold not yet materialized into the cancellable prompt FIFO.
    next: usize,
}

impl ToolRuntimeReminder {
    /// Next elapsed threshold, absent once all five notices have been queued.
    fn deadline(&self) -> Option<Instant> {
        if self.defer_until_background {
            return None;
        }
        THRESHOLDS
            .get(self.next)
            .map(|delay| self.started_at + *delay)
    }
}

impl Harness {
    /// Arm one invocation, removing stale queue entries before display-ID
    /// reuse.
    pub(super) fn start_tool_runtime_reminders(&mut self, call_id: &ToolCallId, now: Instant) {
        self.clear_tool_runtime_reminders(call_id);
        let runtime = &mut self.tool_routing.tool_runtime;
        let Some(owner) = runtime.tool_agents.get(call_id) else {
            // Ownerless peer requests have no agent transcript to notify.
            return;
        };
        let Some(tool) = runtime.pending_tools.get(call_id) else {
            return;
        };
        runtime.reminders.insert(
            call_id.clone(),
            ToolRuntimeReminder {
                defer_until_background: false,
                generation: tau_proto::ObservationId::random(),
                owner: owner.clone(),
                name: tool.name.clone(),
                started_at: now,
                next: 0,
            },
        );
    }

    /// Retract only undelivered advisories; committed transcript history stays.
    pub(super) fn clear_tool_runtime_reminders(&mut self, call_id: &str) {
        let Some(reminder) = self.tool_routing.tool_runtime.reminders.remove(call_id) else {
            return;
        };
        if let Some(agent) = self
            .agent_runtime
            .agent_registry
            .agents
            .get_mut(&reminder.owner)
        {
            agent.dispatch.pending_prompts.retain(|prompt| {
                !matches!(&prompt.source, PendingPromptSource::ToolRuntimeReminder(id) if id.call_id == call_id)
            });
        }
    }

    /// Include elapsed thresholds in the central runtime's ordinary wake timer.
    pub(super) fn next_tool_runtime_reminder_deadline(&self) -> Option<Instant> {
        self.tool_routing
            .tool_runtime
            .reminders
            .values()
            .filter_map(ToolRuntimeReminder::deadline)
            .min()
    }

    /// Queue due advisories with deadlines anchored to their threshold, not
    /// now.
    pub(super) fn process_tool_runtime_reminders_at(&mut self, now: Instant) {
        let mut due = Vec::new();
        for (call_id, reminder) in &mut self.tool_routing.tool_runtime.reminders {
            while let Some(deadline) = reminder.deadline().filter(|deadline| *deadline <= now) {
                let threshold = THRESHOLDS[reminder.next];
                reminder.next += 1;
                due.push((
                    deadline,
                    call_id.clone(),
                    reminder.owner.clone(),
                    reminder.name.clone(),
                    threshold,
                    reminder.generation,
                ));
            }
        }
        // Stable order when several invocations cross a threshold together.
        due.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
        for (deadline, call_id, owner, name, threshold, generation) in due {
            if !self
                .agent_runtime
                .agent_registry
                .agents
                .contains_key(&owner)
            {
                continue;
            }
            let minutes = threshold.as_secs() / 60;
            let elapsed = if minutes < 60 {
                format!("{minutes}m")
            } else {
                format!("{}h", minutes / 60)
            };
            let notice = tau_proto::ContextNotice::builder(format!(
                "Tool has been running for more than {elapsed}."
            ))
            .custom_attribute("tool_call_id", call_id.as_str())
            .expect("fixed attribute name")
            .custom_attribute("tool", name.as_str())
            .expect("fixed attribute name");
            let mut prompt = PendingPrompt::internal(
                notice.render(&[]).expect("valid harness notice attributes"),
            );
            prompt.source = PendingPromptSource::ToolRuntimeReminder(ToolRuntimeReminderId {
                call_id,
                generation,
            });
            prompt.delivery_schedule = DeliverySchedule::advised(
                deadline,
                Some(threshold),
                self.config
                    .accepted_harness_settings
                    .notification_delivery
                    .agent_message,
            )
            .expect("fixed reminder delay fits the monotonic clock");
            self.ensure_prompt_activation_observed(&owner, &mut prompt);
            self.agent_runtime
                .agent_registry
                .agents
                .get_mut(&owner)
                .expect("owner checked above")
                .dispatch
                .pending_prompts
                .push_back(prompt);
        }
    }

    /// Drop an uncommitted stale notice without inventing a transcript fact.
    ///
    /// The normal batch continuation still advances over this empty member;
    /// unrelated suffix prompts and a selected successor keep their ownership.
    pub(super) fn discard_stale_tool_runtime_reminder(
        &mut self,
        sync: Option<&ConversationHeadSync>,
    ) -> bool {
        let Some(sync) = sync else {
            return false;
        };
        let Some(ToolPromptProvenance::Reminder(id)) = &sync.tool_prompt else {
            return false;
        };
        if self
            .tool_routing
            .tool_runtime
            .reminders
            .get(&id.call_id)
            .is_some_and(|reminder| {
                reminder.generation == id.generation && reminder.owner == sync.cid
            })
        {
            return false;
        }
        if let Some(completion) = sync.completion().cloned() {
            let through = self
                .selected_head_for_agent(&sync.cid)
                .unwrap_or(tau_proto::AgentHead::Root);
            self.complete_agent_publish(&sync.cid, completion, through);
        }
        true
    }
}
