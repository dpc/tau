//! Read-only facts retained after one exact durable agent lease is released.

use std::collections::HashSet;

use tau_proto::{Event, PeerMessageReviewReference};

use super::{AgentStore, AgentStoreError, PersistenceAdmissionError};
use crate::PersistedAgentEvent;
use crate::semantic_persistence::StreamIdentity;

/// Facts from this store's most recent prepared history, not a live tree or
/// lease.
#[derive(Debug)]
pub(super) struct RetiredAgentFacts {
    /// Exact first creation occurrence, including identity and time.
    pub(super) creation_record: Option<PersistedAgentEvent>,
    /// Role from the first start, even if it was not the stream's first event.
    pub(super) first_started_role: Option<String>,
    /// Last projected display name.
    pub(super) display_name: Option<String>,
    /// Retained linked worker release receipts.
    receipts: HashSet<PeerMessageReviewReference>,
    /// Retained separately delivered local guidance receipts.
    notices: HashSet<PeerMessageReviewReference>,
}

impl AgentStore {
    /// Drops the exact durable agent generation after the lifecycle owner has
    /// successfully waited for its release. Keeps only historical read facts
    /// and this process's identity reservations.
    pub fn finish_released_agent(
        &mut self,
        released: &crate::ReleasedAgent,
    ) -> Result<(), AgentStoreError> {
        let lease = &released.0;
        let stale = AgentStoreError::Persistence(PersistenceAdmissionError::StaleLease);
        let StreamIdentity::Agent(agent_id) = lease.stream() else {
            return Err(stale);
        };
        if !self
            .persistence_leases
            .get(agent_id)
            .is_some_and(|active| active.is_same_generation_as(lease))
        {
            return Err(stale);
        }
        released.finalize().map_err(AgentStoreError::Persistence)?;
        let projection =
            self.managed_projections
                .remove(agent_id)
                .ok_or(AgentStoreError::Persistence(
                    PersistenceAdmissionError::NotPrepared,
                ))?;
        self.persistence_leases.remove(agent_id);
        self.summaries.remove(agent_id);

        let creation_record = projection.history.first_record.filter(|record| {
            matches!(&record.event, Event::AgentStarted(started) if &started.agent_id == agent_id)
        });
        let display_name = projection.tree.display_name().map(str::to_owned);
        let (receipts, notices) = projection.tree.into_peer_review_worker_receipts();
        self.loaded_tool_call_ids
            .reserve_retired(projection.history.tool_declarations.into_keys());
        self.retired_agents.insert(
            agent_id.clone(),
            RetiredAgentFacts {
                creation_record,
                first_started_role: projection.history.first_started_role,
                display_name,
                receipts,
                notices,
            },
        );
        Ok(())
    }

    /// Checks a worker's history for an exact linked release receipt.
    ///
    /// `None` means no history is available in this store. Reads only this
    /// store's live or retired projection, never a different journal owner.
    #[must_use]
    pub fn worker_peer_review_receipt(
        &self,
        agent_id: &tau_proto::AgentId,
        source: &PeerMessageReviewReference,
    ) -> Option<bool> {
        self.agent(agent_id.as_str())
            .map(|tree| tree.has_peer_review_receipt(source))
            .or_else(|| {
                self.retired_agents
                    .get(agent_id)
                    .map(|facts| facts.receipts.contains(source))
            })
    }

    /// Checks a worker's history for exact local guidance already delivered.
    ///
    /// `None` means no history is available in this store.
    #[must_use]
    pub fn worker_peer_review_notice(
        &self,
        agent_id: &tau_proto::AgentId,
        source: &PeerMessageReviewReference,
    ) -> Option<bool> {
        self.agent(agent_id.as_str())
            .map(|tree| tree.has_peer_review_notice(source))
            .or_else(|| {
                self.retired_agents
                    .get(agent_id)
                    .map(|facts| facts.notices.contains(source))
            })
    }
}
