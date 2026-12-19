//! Owns skill, AGENTS.md, prompt-context, and template discovery projections.
//!
//! This state keeps mutable readiness attempts beside the frozen snapshots and
//! rendered previews whose freshness depends on them.

use super::*;

/// Runtime state for session and per-agent context discovery.
pub(crate) struct ContextDiscoveryState {
    /// Shared refresh state for the harness host.
    pub(super) user: super::user_discovery::UserDiscovery,
    /// Live reads correlated to the actual producer connection.
    pub(super) skill_reads: super::skill_reads::SkillReads,
    /// New configured connections awaiting a fresh packaged-guide declaration.
    pub(super) replacement_sources: HashSet<tau_proto::ConnectionId>,
    /// Selected skill winners keyed by skill name.
    pub(crate) skills: HashMap<tau_proto::SkillName, DiscoveredSkill>,
    /// All discovered candidates retained behind each selected winner.
    pub(crate) skill_candidates: HashMap<tau_proto::SkillName, Vec<DiscoveredSkill>>,
    /// AGENTS.md files in extension delivery order.
    pub(crate) agents_files: Vec<DiscoveredAgentsFile>,
    /// Session-scoped JSON context contributions from extensions.
    pub(crate) agent_context: AgentContextStore,
    /// Registered per-agent prompt-context providers.
    pub(crate) agent_context_providers: HashSet<tau_proto::ConnectionId>,
    /// Registered session-wide prompt-context providers.
    pub(crate) session_context_providers: HashSet<tau_proto::ConnectionId>,
    /// Mutable readiness state for current agent load attempts.
    pub(crate) pending_agents: HashMap<tau_proto::AgentId, AgentDiscovery>,
    /// Exact retained installs authorized by the latest capacity transition.
    pub(super) ready_installs: Vec<(AgentId, tau_proto::AgentInitializationId, u64)>,
    /// Keep nested idle drains during projection publication iterative.
    pub(super) draining_installs: bool,
    /// Installed discovery snapshots, including source inputs for later
    /// refreshes.
    pub(crate) frozen_agents: HashMap<tau_proto::AgentId, AgentDiscovery>,
    /// Undelivered prompt envelopes parked off the global publication queue.
    pub(crate) parked_prompts: HashMap<tau_proto::AgentId, interception::DeferredPublish>,
    /// Exact committed owners paused before any full request is constructed.
    pub(crate) parked_materializations:
        HashMap<tau_proto::AgentId, super::prompt_discovery_render::DiscoveryCheckpointResume>,
    /// Exact FIFO fold continuations awaiting discovery, keyed by runtime
    /// route.
    pub(crate) deferred_folds: HashMap<AgentId, super::tool_runtime::DiscoveryDeferredFold>,
    /// Canonical initialized context projection for each loaded agent.
    pub(crate) initialized_agent_context:
        HashMap<tau_proto::AgentId, tau_proto::HarnessAgentContextInitialized>,
    /// Prompt previews waiting for ordinary context initialization.
    pub(super) pending_rendered_prompts: HashMap<tau_proto::AgentId, PendingRenderedPreview>,
    /// Current canonical full-session skill projection.
    pub(crate) session_skills: tau_proto::HarnessSessionSkillsAvailable,
    /// Extension prompt fragments keyed by source and fragment name.
    pub(crate) prompt_fragments:
        BTreeMap<tau_proto::ConnectionId, BTreeMap<String, PromptFragment>>,
    /// Loaded system-prompt templates keyed by template name.
    pub(crate) system_prompt_templates: HashMap<String, String>,
    /// Reusable configured renderer and exact source parse cache.
    pub(crate) prompt_template_engine: crate::prompt::PromptTemplateEngine,
    /// Sessions whose AGENTS.md and skill discovery completed.
    pub(crate) initialized_sessions: HashSet<SessionId>,
}

impl ContextDiscoveryState {
    /// Retire discovery and extension values together at the end of a live
    /// load.
    pub(super) fn retire_agent(&mut self, agent: &AgentId) {
        self.pending_agents.remove(agent);
        self.frozen_agents.remove(agent);
        self.initialized_agent_context.remove(agent);
        self.agent_context.remove_agent(agent);
    }

    /// Creates the initial built-in discovery projection for one session.
    pub(crate) fn new(
        session_id: SessionId,
        system_prompt_templates: HashMap<String, String>,
    ) -> Self {
        let skills = built_in_discovered_skills();
        let session_skills = tau_proto::HarnessSessionSkillsAvailable {
            session_id,
            skills: effective_skills(&skills),
        };
        let skill_candidates = skills
            .iter()
            .map(|(name, skill)| (name.clone(), vec![skill.clone()]))
            .collect();
        Self {
            user: Default::default(),
            skill_reads: Default::default(),
            skills,
            skill_candidates,
            agents_files: Vec::new(),
            agent_context: AgentContextStore::default(),
            agent_context_providers: HashSet::new(),
            session_context_providers: HashSet::new(),
            pending_agents: HashMap::new(),
            ready_installs: Vec::new(),
            draining_installs: false,
            frozen_agents: HashMap::new(),
            replacement_sources: HashSet::new(),
            parked_prompts: HashMap::new(),
            parked_materializations: HashMap::new(),
            deferred_folds: HashMap::new(),
            initialized_agent_context: HashMap::new(),
            pending_rendered_prompts: HashMap::new(),
            session_skills,
            prompt_fragments: BTreeMap::new(),
            system_prompt_templates,
            prompt_template_engine: PromptTemplateEngine::default(),
            initialized_sessions: HashSet::new(),
        }
    }
}
