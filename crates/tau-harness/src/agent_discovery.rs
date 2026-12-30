//! Discovery state for one correlated agent initialization.

use std::time::Instant;

use crate::discovery::{DiscoveredAgentsFile, DiscoveredSkill};

/// Canonical writes observed while the source's initial scan was in flight.
#[derive(Clone, Default)]
pub(crate) struct PreBindingMutation {
    /// Latest value, including explicit absence after an unset.
    pub(crate) value: Option<tau_proto::CborValue>,
    /// Setter for the latest write, if any.
    pub(crate) mutation_id: Option<tau_proto::AgentMetadataMutationId>,
    /// Earlier setters still owed a supersession result.
    pub(crate) superseded: Vec<tau_proto::AgentMetadataMutationId>,
}

/// Source inputs and effective winners for one agent load.
///
/// Pending discovery replaces the installed snapshot only when it settles.
#[derive(Clone)]
pub(crate) struct AgentDiscovery {
    /// Shared host inputs installed in this load.
    pub(crate) user_generation: u64,
    /// A user-only soft revision can settle an unchanged projection in memory.
    pub(crate) user_refresh_revision: Option<u64>,
    /// Revision advanced by each canonical mutation or admitted initial input.
    pub(crate) revision: u64,
    /// Latest revision already submitted for durable installation.
    pub(crate) publishing_revision: Option<u64>,
    /// Exact interceptor-approved install rejected by definite capacity
    /// pressure.
    pub(crate) retained_install: Option<tau_proto::AgentInitializationContextSet>,
    /// Writes to as-yet unknown source keys, discarded before freezing.
    pub(crate) pre_binding_mutations:
        std::collections::HashMap<tau_proto::AgentMetadataKey, PreBindingMutation>,
    /// Setters superseded before installation, acknowledged as errors with the
    /// next installed view rather than abandoned with a held reservation.
    pub(crate) superseded_refreshes: Vec<tau_proto::DiscoveryRefreshOutcome>,
    /// Source slots replaced by agent declarations rather than inherited
    /// from the session. Unlike catalog authority this survives reconnects.
    pub(crate) agent_sources: std::collections::HashSet<tau_proto::ConnectionId>,
    /// Producer registries this exact agent snapshot will acknowledge on
    /// install.
    pub(crate) catalog_ids:
        std::collections::HashMap<tau_proto::ConnectionId, tau_proto::skill_catalog::CatalogId>,
    /// Source-local workdir bindings with retained user-only fallbacks.
    pub(crate) workdir_sources: std::collections::HashMap<
        tau_proto::ConnectionId,
        crate::discovery_workdir_source::DiscoveryWorkdirSource,
    >,
    /// Exact load attempt that owns this state.
    pub(crate) initialization_id: tau_proto::AgentInitializationId,
    /// Candidate sets seeded from the session baseline and replaced per source.
    pub(crate) skill_candidates:
        std::collections::HashMap<tau_proto::SkillName, Vec<DiscoveredSkill>>,
    /// Effective winners derived atomically from `skill_candidates`.
    pub(crate) skills: std::collections::HashMap<tau_proto::SkillName, DiscoveredSkill>,
    /// Raw ordered AGENTS.md inputs, retained before role filtering.
    pub(crate) agents_files: Vec<DiscoveredAgentsFile>,
    /// Captured providers that have not acknowledged this initialization.
    pub(crate) waiting_on: std::collections::HashSet<tau_proto::ConnectionId>,
}

impl AgentDiscovery {
    /// Initial provider readiness and source-local scans settle independently.
    pub(crate) fn inputs_ready(&self) -> bool {
        self.waiting_on.is_empty() && self.workdir_sources.values().all(|s| s.deadline.is_none())
    }

    /// Transfer one retained configured source to its authoritative replacement
    /// connection without rescanning user inputs or changing load identity.
    pub(crate) fn rebind_source(
        &mut self,
        previous: &tau_proto::ConnectionId,
        replacement: &tau_proto::ConnectionId,
    ) {
        if let Some(mut source) = self.workdir_sources.remove(previous) {
            source.next_scan = Instant::now();
            self.workdir_sources.insert(replacement.clone(), source);
        }
        if self.agent_sources.remove(previous) {
            self.agent_sources.insert(replacement.clone());
        }
        self.catalog_ids.remove(previous);
        // Only the stable source slot moves. Each entry's SkillAddress still
        // names the original issuer until a fresh scan replaces it.
        for skill in self
            .skill_candidates
            .values_mut()
            .flatten()
            .chain(self.skills.values_mut())
        {
            if &skill.source_id == previous {
                skill.source_id = replacement.clone();
            }
        }
        for file in &mut self.agents_files {
            if &file.source_id == previous {
                file.source_id = replacement.clone();
            }
        }
        if self.waiting_on.remove(previous) {
            self.waiting_on.insert(replacement.clone());
        }
    }
}
