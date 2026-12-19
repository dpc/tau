//! Reconcile a newly loaded transcript with this attachment's retained rows.

use std::collections::HashSet;

use tau_proto::{Event, EventDelivery, ObservationId};

/// One socket attachment, including agents no longer in the live roster.
#[derive(Default)]
pub(crate) struct ReplayOccurrences {
    /// Mirror ordered lifecycle deliveries at decode time: the renderer
    /// consumes its own navigation projection asynchronously.
    live: HashSet<tau_proto::AgentId>,
    /// Durable facts already delivered, independent of their projected payload.
    seen: HashSet<ObservationId>,
}

impl ReplayOccurrences {
    /// Reconcile durable rows while preserving synthetic snapshots and live
    /// state changes. A transient tool display may follow its own replay if
    /// interception held it after the canonical terminal was appended.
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
            _ => delivery
                .agent_observation
                .is_none_or(|id| self.seen.insert(id)),
        };
        fresh
            || (!delivery.replay
                && !matches!(
                    delivery.event.as_ref(),
                    Event::ToolError(_)
                        | Event::ToolResultDisplay(_)
                        | Event::ToolBackgroundResultDisplay(_)
                ))
    }
}

#[cfg(test)]
mod tests;
