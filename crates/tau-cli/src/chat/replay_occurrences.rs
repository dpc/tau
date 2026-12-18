//! Reconcile a newly loaded transcript with this attachment's retained rows.

use std::collections::HashSet;

use tau_proto::{Event, EventDelivery, ObservationId, ToolCallId};

/// One socket attachment, including agents no longer in the live roster.
#[derive(Default)]
pub(crate) struct ReplayOccurrences {
    /// Mirror ordered lifecycle deliveries at decode time: the renderer
    /// consumes its own navigation projection asynchronously.
    live: HashSet<tau_proto::AgentId>,
    /// Durable facts already delivered, independent of their projected payload.
    seen: HashSet<ObservationId>,
    /// Live tool displays are separate transient publications. The call ID
    /// stays reserved across retirement, with one terminal per phase.
    foreground: HashSet<ToolCallId>,
    /// A background terminal is distinct from its foreground placeholder.
    background: HashSet<ToolCallId>,
}

impl ReplayOccurrences {
    /// Always deliver live events and synthetic snapshots. During replay,
    /// admit only previously missing journal occurrences.
    pub(crate) fn admit(&mut self, delivery: &EventDelivery) -> bool {
        let fresh = match delivery.event.as_ref() {
            // Creation reinstates live navigation after unload. Fold subsequent
            // renames too, so the initial name cannot replace the current one.
            Event::AgentStarted(started) => {
                self.live.insert(started.agent_id.clone());
                return true;
            }
            Event::SessionAgentUnloaded(unloaded) => {
                self.live.remove(&unloaded.agent_id);
                return true;
            }
            Event::AgentRuntimeUnavailable(unavailable) => {
                self.live.remove(&unavailable.agent_id);
                return true;
            }
            Event::AgentDisplayNameSet(_) => return true,
            // A message for an unavailable target populates only the global
            // transcript. Its first replay after load still owes a worker row.
            event
                if event
                    .message_agent_target()
                    .is_some_and(|target| !self.live.contains(target.as_str())) =>
            {
                return true;
            }
            Event::ToolError(error) | Event::ProviderToolError(error) => {
                self.foreground.insert(error.call_id.clone())
            }
            Event::ToolResultDisplay(result) => self.foreground.insert(result.call_id.clone()),
            Event::ToolBackgroundResultDisplay(result) => {
                self.background.insert(result.call_id.clone())
            }
            _ => delivery
                .agent_observation
                .is_none_or(|id| self.seen.insert(id)),
        };
        !delivery.replay || fresh
    }
}

#[test]
fn reload_replays_only_missing_occurrences_and_current_snapshots() {
    use tau_proto::{AgentId, AgentUserInteractionRecorded, UnixMicros};
    let event = Event::AgentUserInteractionRecorded(AgentUserInteractionRecorded {
        agent_id: AgentId::parse("worker").expect("agent id"),
    });
    let mut attachment = ReplayOccurrences::default();
    let mut delivery = EventDelivery::live(UnixMicros::new(1), event);
    delivery.agent_observation = Some(ObservationId::from_bytes([1; 16]));
    assert!(attachment.admit(&delivery));
    delivery.replay = true;
    assert!(!attachment.admit(&delivery));
    // Same body and timestamp, different occurrence while the agent was away.
    delivery.agent_observation = Some(ObservationId::from_bytes([2; 16]));
    assert!(attachment.admit(&delivery));
    assert!(!attachment.admit(&delivery));
    assert!(ReplayOccurrences::default().admit(&delivery));
    delivery.agent_observation = None;
    assert!(attachment.admit(&delivery));
    assert!(attachment.admit(&delivery));
}

#[test]
fn reload_correlates_live_tool_error_with_canonical_failure() {
    let error = tau_proto::ToolError {
        captured_output: None,
        presentation: Default::default(),
        call_id: "historical-call".into(),
        tool_name: tau_proto::ToolName::new("fixture"),
        tool_type: tau_proto::ToolType::Function,
        message: "historical failure".to_owned(),
        details: None,
        originator: tau_proto::PromptOriginator::User,
        display: None,
    };
    let mut attachment = ReplayOccurrences::default();
    assert!(attachment.admit(&EventDelivery::direct(Event::ToolError(error.clone()))));
    let mut replay = EventDelivery::replay(
        tau_proto::UnixMicros::new(2),
        Event::ProviderToolError(error),
    );
    replay.agent_observation = Some(ObservationId::from_bytes([3; 16]));
    assert!(!attachment.admit(&replay));
    assert!(ReplayOccurrences::default().admit(&replay));
}
