//! Read-only reconciliation over existing scheduler owners, never journal
//! scans.

use tau_proto::{MessagePendingOutcome as Outcome, MessagePendingRequest, MessagePendingResult};

use super::*;
use crate::agent::PendingMessageWakeSource;

impl Harness {
    /// Answer only the authenticated configured publisher on its current frame.
    pub(super) fn handle_message_pending_request(
        &mut self,
        source: &tau_proto::ConnectionId,
        request: MessagePendingRequest,
        admission: ExtensionFrameAdmission,
    ) {
        let outcome = self.message_pending_snapshot(source, &request, &admission);
        let _ = self.runtime_io.bus.send_to(
            source,
            None,
            HarnessOutputMessage::MessagePendingResult(MessagePendingResult {
                request_id: request.request_id,
                outcome,
            }),
        );
    }

    /// Retain unavailable state as unknown rather than fabricating retirement.
    fn message_pending_snapshot(
        &self,
        source: &tau_proto::ConnectionId,
        request: &MessagePendingRequest,
        admission: &ExtensionFrameAdmission,
    ) -> Outcome {
        let entry = self.extensions.entries.get(source).filter(|entry| {
            entry.state != ExtensionState::Disconnected
                && entry
                    .peer_capabilities
                    .contains(&tau_proto::PeerCapability::MessageBridge)
        });
        let Some(entry) = entry.filter(|_| {
            self.extension_frame_admission_is_current(admission)
                && !self.session_runtime.shutdown_published
                && request.session_id == self.session_runtime.current_session_id
                && !request.request_id.is_empty()
                && request.request_id.len() <= 128
        }) else {
            return Outcome::Rejected {
                reason: "unauthorized or invalid pending request".to_owned(),
            };
        };
        let registry = &self.agent_runtime.agent_registry;
        let live = registry
            .agent_routes
            .get(&request.agent_id)
            .and_then(|cid| registry.agents.get(cid))
            .filter(|agent| {
                agent.identity.session_id == request.session_id
                    && agent.identity.agent_id.as_deref() == Some(request.agent_id.as_str())
                    && !agent.dispatch.terminating
                    && registry.roster_loaded.contains(&request.agent_id)
                    && !registry
                        .pending_operator_unloads
                        .contains_key(&request.agent_id)
            });
        let starting = registry
            .start_coordinator
            .operations
            .values()
            .find(|operation| {
                operation.phase != start_coordinator::StartPhase::AwaitAcceptedCommit
                    && operation.phase != start_coordinator::StartPhase::ClosingFailure
                    && operation.session_generation == admission.session_generation
                    && operation.pending.agent_id == request.agent_id.as_str()
            });
        if live.is_none() && starting.is_none() {
            return Outcome::Unknown {
                reason: "authoritative recipient scheduler is unavailable".to_owned(),
            };
        }
        let publisher = tau_proto::MessagePublisherId::from_extension_name(&entry.name);
        let mut message_ids = live
            .into_iter()
            .flat_map(|agent| &agent.dispatch.pending_message_wakes)
            .chain(
                starting
                    .into_iter()
                    .flat_map(|operation| &operation.pending.pending_agent_message_wakes),
            )
            .filter_map(|wake| match &wake.source {
                PendingMessageWakeSource::MessageFact {
                    identity: Some(identity),
                    ..
                } if identity.publisher == publisher => Some(identity.message_id.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        message_ids.sort();
        message_ids.dedup();
        Outcome::Snapshot { message_ids }
    }
}
