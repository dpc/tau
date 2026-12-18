//! Existing durable agent recovery and non-I/O installation.

use std::path::PathBuf;
use std::sync::{Arc, Weak};

use tau_proto::{AgentId, ObservationId};

use super::{
    AgentStore, AgentStoreError, LoadedToolCallIds, ManagedAgentProjection,
    records_begin_with_creation,
};
use crate::{
    AgentSummary, AgentTree, PersistenceAdmissionError, PersistenceLease, SemanticPersistenceOwner,
};

/// The exact owner and canonical directory for an off-loop recovery request.
pub struct AgentPreparation {
    /// Identity used to register an existing stream.
    agent_id: AgentId,
    /// Canonical directory selected by the capturing store.
    directory: PathBuf,
    /// Owner that must acquire and recover the existing stream.
    owner: Arc<SemanticPersistenceOwner>,
    /// Exact creation required for a historical reopen.
    expected_creation: Option<crate::semantic_persistence::HistoricalCreation>,
}

/// A recovered generation and replay projection ready for non-I/O installation.
#[must_use = "install the recovered agent or release its lease"]
pub struct RecoveredAgent {
    /// Identity whose existing journal was replayed.
    agent_id: AgentId,
    /// Canonical directory selected by the capturing store.
    directory: PathBuf,
    /// Exact owner identity, without prolonging its lifetime on installation.
    owner: Weak<SemanticPersistenceOwner>,
    /// Exact prepared generation to install or release.
    lease: PersistenceLease,
    /// Replayed tree, summary and sized accepted history.
    projection: ManagedAgentProjection,
    /// Unique tool-call identities from the recovered tree.
    tool_call_ids: LoadedToolCallIds,
}

impl AgentPreparation {
    /// Requires this historical reopen to match the original creation
    /// observation.
    #[must_use]
    pub fn expect_creation(mut self, id: ObservationId) -> Self {
        self.expected_creation = Some(crate::semantic_persistence::HistoricalCreation::Exact(id));
        self
    }

    /// Recover an unloaded historical session member after restart. Require
    /// matching sequence-zero creation under a fresh lock at the ordered cut.
    #[must_use]
    pub fn historical_member(mut self) -> Self {
        self.expected_creation
            .get_or_insert(crate::semantic_persistence::HistoricalCreation::ById);
        self
    }

    /// Prepares an existing generation and builds its replay projection
    /// off-loop.
    pub fn recover(self) -> Result<RecoveredAgent, AgentStoreError> {
        let prepared = self
            .owner
            .prepare_existing_agent(
                self.agent_id.clone(),
                self.directory.join("events.cbor"),
                self.expected_creation,
            )
            .map_err(AgentStoreError::Persistence)?;
        // Preparation already validated this exact tree fold on the persistence
        // worker before making the generation active.
        let tree = AgentTree::from_events(self.agent_id.clone(), &prepared.events);
        let mut summary = AgentSummary::default();
        for record in &prepared.events {
            summary.apply(record);
        }
        let mut tool_call_ids = LoadedToolCallIds::default();
        tool_call_ids.extend_nodes(tree.nodes());
        Ok(RecoveredAgent {
            agent_id: self.agent_id,
            directory: self.directory,
            owner: Arc::downgrade(&self.owner),
            lease: prepared.lease,
            projection: ManagedAgentProjection::from_replay(tree, summary, prepared.events),
            tool_call_ids,
        })
    }
}

impl RecoveredAgent {
    /// Returns the exact lease to keep for cleanup if installation is skipped
    /// or fails.
    #[must_use]
    pub fn lease(&self) -> &PersistenceLease {
        &self.lease
    }

    /// Returns the observation identity of the matching sequence-zero creation
    /// fact.
    #[must_use]
    pub fn creation_observation_id(&self) -> Option<ObservationId> {
        let record = self.projection.history.first_record.as_ref()?;
        records_begin_with_creation(&self.agent_id, std::slice::from_ref(record))
            .then_some(record.observation_id)
    }
}

impl AgentStore {
    /// Captures existing recovery authority without opening or registering a
    /// journal.
    pub fn existing_agent_preparation(
        &self,
        agent_id: &AgentId,
    ) -> Result<AgentPreparation, AgentStoreError> {
        let owner = self
            .persistence_owner
            .as_ref()
            .ok_or(AgentStoreError::Persistence(
                PersistenceAdmissionError::Unavailable,
            ))?;
        Ok(AgentPreparation {
            agent_id: agent_id.clone(),
            directory: self.agent_dir(agent_id.as_str()),
            owner: Arc::clone(owner),
            expected_creation: None,
        })
    }

    /// Installs a projection only under its matching owner, canonical
    /// directory, and still-prepared generation, without I/O.
    ///
    /// The caller must retain a copy of the lease and arrange off-loop release
    /// if installation fails. Failure leaves the store unchanged.
    pub fn install_recovered_agent(
        &mut self,
        recovered: RecoveredAgent,
    ) -> Result<(), AgentStoreError> {
        let matching_owner = self
            .persistence_owner
            .as_ref()
            .is_some_and(|owner| recovered.owner.ptr_eq(&Arc::downgrade(owner)));
        if !matching_owner
            || recovered.directory != self.agent_dir(recovered.agent_id.as_str())
            || self.persistence_leases.contains_key(&recovered.agent_id)
        {
            return Err(AgentStoreError::Persistence(
                PersistenceAdmissionError::StaleLease,
            ));
        }
        recovered
            .lease
            .validate_agent_io_authority()
            .map_err(AgentStoreError::Persistence)?;
        let has_creation = recovered.creation_observation_id().is_some();
        let RecoveredAgent {
            agent_id,
            lease,
            projection,
            tool_call_ids,
            ..
        } = recovered;
        if has_creation {
            self.created_agents.insert(agent_id.clone());
        }
        self.summaries
            .insert(agent_id.clone(), projection.summary.clone());
        // Retire any inspection tree; only the managed projection stays
        // current.
        self.agents.remove(&agent_id);
        self.retired_agents.remove(&agent_id);
        self.loaded_tool_call_ids.merge_recovered(tool_call_ids);
        self.persistence_leases.insert(agent_id.clone(), lease);
        self.managed_projections.insert(agent_id, projection);
        Ok(())
    }
}
