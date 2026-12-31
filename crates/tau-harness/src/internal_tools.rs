//! Injection point for harness-internal tools owned by higher crates.

use std::borrow::Cow;
#[cfg(test)]
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use tau_proto::peer_consent::PeerDirections;
use tau_proto::{
    CborValue, Event, ModelId, SessionId, StartAgentRequest, ToolCallId, ToolError, ToolName,
    ToolProgress, ToolResult, ToolSpec, ToolUseState, WorkStatusSnapshot,
};

#[cfg(test)]
use crate::agent as path_crate_agent;
use crate::discovery::DiscoveredSkillSource;
use crate::error::HarnessError;
use crate::harness::Harness;
use crate::internal_self_extension::InternalSelfExtension;
use crate::{
    AgentId, AgentToolCall, event as path_crate_event, runtime_dir as path_crate_runtime_dir,
};

/// A handler for tools implemented inside the harness process.
pub trait InternalToolHandler: Send + Sync {
    /// Tool specifications this handler registers as internal tools.
    fn tool_specs(&self) -> Vec<ToolSpec>;

    /// Hide an internal tool from model-facing schemas and suggestions.
    /// The ordinary role and caller checks still govern invocation.
    fn hide_from_model(&self, _internal_tool_name: &ToolName) -> bool {
        false
    }

    /// Optional independent policy group for one registered tool.
    fn tool_group(&self, _internal_tool_name: &ToolName) -> Option<tau_proto::ToolGroup> {
        None
    }

    /// Optional prompt guidance shown only when this tool is available.
    fn tool_prompt_fragment(
        &self,
        _internal_tool_name: &ToolName,
    ) -> Option<tau_proto::PromptFragment> {
        None
    }

    /// Return true when this handler owns `internal_tool_name`.
    fn handles(&self, internal_tool_name: &ToolName) -> bool;

    /// React to a committed event.
    ///
    /// Internal tools observe the same durable lifecycle events as external
    /// extensions. The harness sends `ToolStarted` only to handlers whose
    /// [`Self::handles`] predicate accepts the resolved internal name. Later
    /// correlation events such as `StartAgentResult` remain broadcast in
    /// handler registration order, so each handler must filter those events
    /// itself.
    fn handle_event(
        &self,
        host: &mut InternalToolHost<'_>,
        event: &Event,
    ) -> Result<(), HarnessError> {
        let _ = host;
        let _ = event;
        Ok(())
    }
}

/// Shared reference-counted internal tool handler.
pub type InternalToolHandlers = Vec<Arc<dyn InternalToolHandler>>;

#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct InternalToolDispatchWork {
    /// Ownership predicates evaluated while selecting a started tool's handler.
    pub(crate) ownership_predicate_visits: usize,
    /// Handlers invoked after event-specific selection.
    pub(crate) handler_invocations: usize,
    /// Deep argument clones made while materializing an internal call.
    pub(crate) argument_clones: usize,
}

#[cfg(test)]
thread_local! {
    /// Production-path work retained for deterministic dispatch tests.
    static INTERNAL_TOOL_DISPATCH_WORK: Cell<InternalToolDispatchWork> =
        const { Cell::new(InternalToolDispatchWork {
            ownership_predicate_visits: 0,
            handler_invocations: 0,
            argument_clones: 0,
        }) };
}

#[cfg(test)]
fn record_internal_tool_dispatch_work(update: impl FnOnce(&mut InternalToolDispatchWork)) {
    INTERNAL_TOOL_DISPATCH_WORK.with(|work| {
        let mut current = work.get();
        update(&mut current);
        work.set(current);
    });
}

#[cfg(test)]
pub(crate) fn reset_internal_tool_dispatch_work() {
    INTERNAL_TOOL_DISPATCH_WORK.with(|work| work.set(InternalToolDispatchWork::default()));
}

#[cfg(test)]
pub(crate) fn internal_tool_dispatch_work() -> InternalToolDispatchWork {
    INTERNAL_TOOL_DISPATCH_WORK.with(Cell::get)
}

/// Public snapshot of one skill known to the harness.
#[derive(Clone)]
pub struct InternalSkill {
    /// Skill name used as the `skill` query exact match.
    pub name: String,
    /// Short human-facing description.
    pub description: String,
    /// Markdown source for loading or content search.
    pub source: InternalSkillSource,
}

/// Redacted current-session agent summary exposed to the opt-in `agent_list`
/// built-in tool.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InternalAgentSummary {
    /// Stable public agent id.
    pub agent_id: String,
    /// Immutable creation role.
    pub role: String,
    /// Role group containing the creation role.
    pub group: String,
    /// Current-session lifecycle state.
    pub state: InternalAgentState,
}

/// Lifecycle states exposed by the built-in `agent_list` tool.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InternalAgentState {
    /// Accepted creation has not dispatched yet.
    Pending,
    /// Resumable endpoint is idle.
    Idle,
    /// Resumable endpoint is running.
    Running,
    /// Cold restore retained the transcript but could not reconstruct its
    /// route.
    RestoredUnavailable,
    /// Known endpoint has unloaded.
    Stopped,
}

impl InternalAgentState {
    /// Stable tool-facing spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Idle => "idle",
            Self::Running => "running",
            Self::RestoredUnavailable => "restored_unavailable",
            Self::Stopped => "stopped",
        }
    }

    /// Parse one tool-facing spelling.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "pending" => Some(Self::Pending),
            "idle" => Some(Self::Idle),
            "running" => Some(Self::Running),
            "restored_unavailable" => Some(Self::RestoredUnavailable),
            "stopped" => Some(Self::Stopped),
            _ => None,
        }
    }
}

/// Public snapshot of a skill Markdown source.
#[derive(Clone)]
pub enum InternalSkillSource {
    /// An extension-announced skill backed by an on-disk Markdown file.
    File(PathBuf),
    /// An owner-bound slot. Its path is a reference label, not a local file.
    Owner {
        path: PathBuf,
        address: crate::discovery::SkillAddress,
    },
    /// A Tau built-in skill embedded into the harness binary.
    BuiltIn { content: Cow<'static, str> },
}

impl InternalSkillSource {
    /// Human-readable source label for warnings.
    pub fn label(&self) -> String {
        match self {
            Self::File(path) | Self::Owner { path, .. } => path.display().to_string(),
            Self::BuiltIn { .. } => "built-in skill".to_owned(),
        }
    }
}

/// Narrow facade exposed to internal tool handler crates.
///
/// Internal tools should behave like ordinary event-log-driven tools: they
/// register specs, observe committed lifecycle events, and publish normal
/// tool results/errors instead of being special-cased by the harness. This
/// facade exists only for the parts that cannot sensibly live outside the
/// harness, such as synchronized access to conversation, background-tool,
/// or side-agent state. Every method runs on the harness event-loop thread,
/// so handlers can consult or update that state without racing the event log
/// handler.
pub struct InternalToolHost<'a> {
    harness: &'a mut Harness,
}

/// Opaque proof that one committed internal-tool start belongs to its calling
/// model agent rather than a configured extension.
pub struct AgentOwnedInternalToolCall {
    /// Authenticated origin of an admitted Python information read, if nested.
    exec_prompt: Option<tau_proto::AgentPromptId>,
    /// Calling conversation selected from harness-owned routing.
    conversation_id: AgentId,
    /// Materialized internal call.
    call: AgentToolCall,
    /// Model-visible tool name.
    visible_tool_name: ToolName,
}

/// Authoritative runtime metadata for the model agent invoking an internal
/// tool.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct InternalSelfInfo {
    /// Ready extension instances and their self-reported build metadata.
    pub extensions: Vec<InternalSelfExtension>,
    /// Stable public identity of the calling agent.
    pub agent_id: tau_proto::AgentId,
    /// Session that owns the calling agent.
    pub session_id: SessionId,
    /// Durable session directory, absent when the session has no persistent
    /// directory.
    pub session_dir: Option<PathBuf>,
    /// Exact provider-qualified model captured for the prompt that made the
    /// call.
    pub model: ModelId,
    /// Exact reasoning effort captured for the prompt that made the call.
    pub effort: tau_proto::ReasoningSelection,
    /// Latest model-qualified provider input accounting and effective capacity.
    pub context: InternalSelfContext,
    /// Effective inference and named standalone compaction configuration.
    pub compaction: InternalSelfCompaction,
    /// Current validated quota state for the prompt model's provider.
    pub provider_quota: Option<InternalSelfProviderQuota>,
    /// Current canonical harness-owned semantic work status.
    pub work_status: WorkStatusSnapshot,
}

/// Model-qualified context accounting exposed to the calling agent.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct InternalSelfContext {
    /// Latest provider-reported input tokens for the selected branch and model.
    pub input_tokens: Option<tau_proto::TokenCount>,
    /// Cached portion of the latest provider-reported input tokens.
    pub cached_tokens: Option<tau_proto::TokenCount>,
    /// Total context window advertised for the prompt model.
    pub context_window: Option<tau_proto::TokenCount>,
    /// Effective legal input capacity published for the prompt model.
    pub input_token_limit: Option<tau_proto::TokenCount>,
}

/// Effective compaction configuration exposed to the calling agent.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct InternalSelfCompaction {
    /// Actionable provider-inline compaction trigger, when supported.
    pub inference: Option<String>,
    /// Whether context overflow can trigger standalone recovery.
    pub overflow: bool,
    /// Deterministically ordered named standalone policies, excluding zero
    /// thresholds.
    pub named: Vec<InternalSelfCompactionPolicy>,
}

/// One effective named standalone compaction policy.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct InternalSelfCompactionPolicy {
    /// Configured policy name.
    pub name: String,
    /// Resolved token threshold, absent only when the configured boundary
    /// cannot be resolved.
    pub threshold: Option<tau_proto::TokenCount>,
    /// Lifecycle point at which the policy checks its threshold.
    pub at: tau_config::settings::ContextPolicyPoint,
    /// Delay from the committed finish for idle policies.
    pub idle: Option<tau_config::settings::CompactionIdle>,
    /// Work statuses accepted by the policy, or every status when absent.
    pub statuses: Option<Vec<tau_proto::AgentWorkStatusPhase>>,
    /// Effective policy state.
    pub state: &'static str,
}

/// Validated current quota state for the prompt model's provider.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct InternalSelfProviderQuota {
    /// Age in seconds of the exact model-to-pool binding, when one exists.
    pub model_binding_age_seconds: Option<u64>,
    /// Provider-normalized quota pools bound to the exact prompt model.
    pub model_limit_ids: Vec<tau_proto::ProviderQuotaLimitId>,
    /// Deterministically ordered current provider quota windows.
    pub windows: Vec<InternalSelfProviderQuotaWindow>,
}

/// One provider-neutral quota window prepared for compact self display.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct InternalSelfProviderQuotaWindow {
    /// Provider-normalized quota pool.
    pub limit_id: tau_proto::ProviderQuotaLimitId,
    /// Provider-normalized window identifier.
    pub window_id: tau_proto::ProviderQuotaWindowId,
    /// Used quota in basis points.
    pub used_basis_points: u16,
    /// Provider-declared window duration.
    pub window_seconds: u64,
    /// Age of the provider usage observation.
    pub observed_age_seconds: Option<u64>,
    /// Provider-declared absolute reset boundary.
    pub reset_at_unix_seconds: Option<u64>,
    /// Current remaining seconds derived from existing trusted relative timing.
    pub remaining_seconds: Option<i64>,
    /// Whether the exact prompt model is explicitly bound to this pool.
    pub applies_to_model: bool,
}

impl AgentOwnedInternalToolCall {
    /// Check the same occurrence that submitted the off-loop trace read.
    pub(crate) fn live_trace_call(&self, h: &Harness) -> bool {
        let cid = self.conversation_id();
        let call = self.call();
        if let Some(prompt) = &self.exec_prompt {
            h.exec_agent_owned_prompt(&call.id, &call.name, cid) == Some(prompt)
        } else {
            call.call_ref.is_some()
                && h.wait_tool_call_ref(cid, &call.id) == call.call_ref
                && h.tool_routing.tool_runtime.tool_agents.get(&call.id) == Some(cid)
                && h.is_running_tool_call(&call.id)
        }
    }

    /// Return the calling conversation.
    pub fn conversation_id(&self) -> &AgentId {
        &self.conversation_id
    }

    /// Return the validated agent-owned call.
    pub fn call(&self) -> &AgentToolCall {
        &self.call
    }

    /// Return the model-visible tool name.
    pub fn visible_tool_name(&self) -> &ToolName {
        &self.visible_tool_name
    }
}

impl Harness {
    /// Resolve the calling role's compaction settings against the prompt model.
    pub(crate) fn self_compaction_info(
        &self,
        model: &ModelId,
        model_info: Option<&tau_proto::ProviderModelInfo>,
        role: Option<&tau_config::settings::AgentRole>,
    ) -> InternalSelfCompaction {
        use tau_config::settings::{CompactionPolicyThreshold, RoleCompaction};

        let inference_policy = role
            .and_then(|role| role.inference_compaction)
            .unwrap_or(RoleCompaction::ProviderDefault);
        let inline = model_info.is_some_and(|info| info.supports_compaction);
        let standalone = model_info.is_some_and(|info| {
            info.supports_standalone_compaction && !info.standalone_compaction_generation_negative
        });
        let inference = match inference_policy {
            RoleCompaction::Disabled => None,
            RoleCompaction::ProviderDefault => None,
            RoleCompaction::Threshold(tokens) => inline.then(|| format!("threshold={tokens}")),
            RoleCompaction::Reserve(reserve) => {
                let threshold =
                    crate::model::compaction_threshold_from_reserve(model, model_info, reserve)
                        .ok()
                        .map(tau_proto::TokenCount::get);
                inline
                    .then_some(threshold)
                    .flatten()
                    .map(|threshold| format!("threshold={threshold}"))
            }
        };
        let named = role
            .into_iter()
            .flat_map(|role| role.compactions.iter())
            .filter_map(|(name, policy)| {
                let threshold = match policy.threshold {
                    CompactionPolicyThreshold::ProviderDefault => {
                        model_info.and_then(|info| info.standalone_compaction_threshold)
                    }
                    CompactionPolicyThreshold::Tokens(tokens) => {
                        Some(tau_proto::TokenCount::new(tokens))
                    }
                    CompactionPolicyThreshold::Reserve(reserve) => {
                        crate::model::compaction_threshold_from_reserve(model, model_info, reserve)
                            .ok()
                    }
                };
                if threshold == Some(tau_proto::TokenCount::ZERO) {
                    return None;
                }
                let state = if !policy.enable {
                    "disabled"
                } else if threshold.is_some() {
                    "enabled"
                } else {
                    "threshold_unavailable"
                };
                Some(InternalSelfCompactionPolicy {
                    name: name.clone(),
                    threshold,
                    at: policy.when.at,
                    idle: policy.when.idle,
                    statuses: policy.when.statuses.clone(),
                    state,
                })
            })
            .collect();
        InternalSelfCompaction {
            inference,
            overflow: standalone && inference_policy != RoleCompaction::Disabled,
            named,
        }
    }

    /// Project the existing validated provider quota cache for the prompt
    /// model.
    pub(crate) fn self_provider_quota_info(
        &self,
        model: &ModelId,
    ) -> Option<InternalSelfProviderQuota> {
        let current = self.current_provider_quota(&model.provider)?;
        let now_unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|duration| u64::try_from(duration.as_millis()).ok());
        let binding = current
            .route_bindings
            .iter()
            .find(|binding| binding.model == *model);
        let mut model_limit_ids = binding
            .map(|binding| binding.limit_ids.clone())
            .unwrap_or_default();
        model_limit_ids.sort();
        let model_binding_age_seconds = binding
            .and_then(|binding| elapsed_seconds(binding.observed_at_unix_ms.get(), now_unix_ms));
        let mut windows = current
            .windows
            .iter()
            .map(|window| InternalSelfProviderQuotaWindow {
                limit_id: window.key.limit_id.clone(),
                window_id: window.key.window_id.clone(),
                used_basis_points: window.used_basis_points,
                window_seconds: window.window_seconds.get(),
                observed_age_seconds: elapsed_seconds(
                    window.usage_observed_at_unix_ms.get(),
                    now_unix_ms,
                ),
                reset_at_unix_seconds: window
                    .reset_at_unix_seconds
                    .map(tau_proto::UnixSeconds::get),
                remaining_seconds: current_relative_remaining_seconds(window, now_unix_ms),
                applies_to_model: model_limit_ids.contains(&window.key.limit_id),
            })
            .collect::<Vec<_>>();
        windows.sort_by(|left, right| {
            (&left.limit_id, &left.window_id).cmp(&(&right.limit_id, &right.window_id))
        });
        Some(InternalSelfProviderQuota {
            model_binding_age_seconds,
            model_limit_ids,
            windows,
        })
    }
}

#[cfg(test)]
#[path = "internal_tools/tests.rs"]
mod tests;

/// Return elapsed whole seconds when the provider timestamp is not in the
/// future.
fn elapsed_seconds(observed_unix_ms: u64, now_unix_ms: Option<u64>) -> Option<u64> {
    now_unix_ms?
        .checked_sub(observed_unix_ms)
        .map(|millis| millis / 1_000)
}

/// Advance existing provider-relative quota timing to the self-info
/// observation.
fn current_relative_remaining_seconds(
    window: &tau_proto::ProviderQuotaWindow,
    now_unix_ms: Option<u64>,
) -> Option<i64> {
    let remaining = window.remaining_seconds_at_timing_anchor?.get();
    let anchor = window.timing_anchor_observed_at_unix_ms?.get();
    let elapsed = elapsed_seconds(anchor, now_unix_ms)?;
    if elapsed > 15 * 60 {
        return None;
    }
    remaining.checked_sub(i64::try_from(elapsed).ok()?)
}

impl<'a> InternalToolHost<'a> {
    pub(crate) fn new(harness: &'a mut Harness) -> Self {
        Self { harness }
    }

    /// Register a harness-process internal tool.
    pub fn register_internal_tool(&mut self, spec: ToolSpec, group: Option<tau_proto::ToolGroup>) {
        if let Some(group) = group {
            let _ = self
                .harness
                .tool_routing
                .registry
                .register_internal_with_group(crate::harness::harness_connection_id(), spec, group);
        } else {
            let _ = self
                .harness
                .tool_routing
                .registry
                .register_internal(crate::harness::harness_connection_id(), spec);
        }
    }

    /// Normalize an activating-input wait timeout against this harness's
    /// validated configuration.
    pub fn normalized_wait_timeout_minutes(
        &self,
        arguments: &CborValue,
    ) -> Result<Option<u64>, String> {
        self.harness
            .normalized_input_wait_timeout_minutes(arguments)
    }

    /// Resolve a wait target's visible tool name from owner-scoped runtime
    /// tracking, including background calls and retained completions.
    pub fn wait_target_tool_name(&self, owner: &AgentId, target: &ToolCallId) -> Option<ToolName> {
        self.harness.wait_target_tool_name(owner, target)
    }

    /// Return a cloned snapshot of skills discovered by the harness.
    pub fn discovered_skills(&self, conversation_id: &AgentId) -> Vec<InternalSkill> {
        let role = self
            .harness
            .agent_runtime
            .agent_registry
            .agents
            .get(conversation_id)
            .map(|agent| self.harness.role_name_for_agent(agent))
            .unwrap_or_else(|| self.harness.config.selected_role.clone());
        let group = self.harness.role_group_name_for_role(&role);
        let skills = self
            .harness
            .agent_runtime
            .agent_registry
            .agents
            .get(conversation_id)
            .and_then(|agent| agent.identity.agent_id.clone())
            .and_then(|agent_id| {
                self.harness
                    .prompt_coordination
                    .context_discovery
                    .frozen_agents
                    .get(&agent_id)
            })
            .map_or(
                &self.harness.prompt_coordination.context_discovery.skills,
                |snapshot| &snapshot.skills,
            );
        skills
            .iter()
            .filter(|(_, skill)| !skill.disable_model_invocation)
            .filter(|(_, skill)| skill.visibility.allows(&role, &group))
            .map(|(name, skill)| InternalSkill {
                name: name.as_str().to_owned(),
                description: skill.description.clone(),
                source: match &skill.source {
                    DiscoveredSkillSource::Catalog {
                        path,
                        address: None,
                        ..
                    } => InternalSkillSource::File(path.clone()),
                    DiscoveredSkillSource::Catalog {
                        path,
                        address: Some(address),
                        ..
                    } => InternalSkillSource::Owner {
                        path: path.clone(),
                        address: address.clone(),
                    },
                    DiscoveredSkillSource::BuiltIn { content } => InternalSkillSource::BuiltIn {
                        content: Cow::Borrowed(content),
                    },
                },
            })
            .collect()
    }

    /// Identifies one model-visible frozen inventory, including same-path
    /// refreshes.
    pub fn skill_revision(
        &self,
        cid: &AgentId,
    ) -> Option<(u64, tau_proto::AgentInitializationId, u64)> {
        let agent = self.harness.agent_runtime.agent_registry.agents.get(cid)?;
        let id = agent.identity.agent_id.as_ref()?;
        let discovery = &self.harness.prompt_coordination.context_discovery;
        if discovery.pending_agents.contains_key(id) {
            return None;
        }
        let frozen = discovery.frozen_agents.get(id)?;
        Some((
            agent.identity.runtime_incarnation,
            frozen.initialization_id.clone(),
            frozen.revision,
        ))
    }

    /// Read one selected model-visible owner slot and return only to this
    /// operation. Revalidate the frozen revision and call before consuming it.
    pub fn read_owner_skill(
        &mut self,
        cid: AgentId,
        call_id: ToolCallId,
        skill: &InternalSkill,
        complete: impl FnOnce(&mut InternalToolHost<'_>, Result<tau_skills::LoadedSkillContent, String>)
        + Send
        + 'static,
    ) {
        let InternalSkillSource::Owner { address, .. } = &skill.source else {
            complete(self, Err("not an owner-backed skill".into()));
            return;
        };
        let revision = self.skill_revision(&cid);
        let name = skill.name.clone();
        let requested = address.clone();
        let address = requested.clone();
        let selected = move |h: &Harness, cid: &AgentId| {
            let agent = h.agent_runtime.agent_registry.agents.get(cid)?;
            let role = h.role_name_for_agent(agent);
            let skill = h
                .prompt_coordination
                .context_discovery
                .frozen_agents
                .get(agent.identity.agent_id.as_ref()?)?
                .skills
                .get(name.as_str())?;
            (skill.visibility.allows(&role, &h.role_group_name_for_role(&role)) && !skill.disable_model_invocation
                && matches!(&skill.source, DiscoveredSkillSource::Catalog { address: Some(active), .. } if active == &address)).then_some(())
        };
        if revision.is_none() || selected(self.harness, &cid).is_none() {
            complete(self, Err("skill selection changed".into()));
            return;
        }
        let requested = self.harness.request_skill_read(
            Some((cid.clone(), call_id.clone())),
            None,
            requested,
            Box::new(move |harness, result| {
                let mut host = InternalToolHost::new(harness);
                if !host.harness.live_skill_read(&cid, &call_id) {
                    return;
                }
                let result = if host.skill_revision(&cid) == revision
                    && selected(host.harness, &cid).is_some()
                {
                    result
                } else {
                    Err("skill selection changed".into())
                };
                complete(&mut host, result);
            }),
        );
        if let Err((complete, error)) = requested {
            complete(self.harness, Err(error.into()));
        }
    }

    /// Emit an important informational message to the user.
    pub fn emit_info_important(&mut self, message: &str) {
        self.harness.emit_info_important(message);
    }

    /// Retain a file-specific malformed context header warning for UI replay.
    pub fn emit_context_frontmatter_warning(&mut self, source: &str, warning: &str) {
        self.harness
            .emit_context_frontmatter_warning(Path::new(source), warning);
    }

    /// Ensure and return the agent id for a conversation.
    pub fn ensure_agent_id_for_agent(&mut self, conversation_id: &AgentId) -> Option<String> {
        self.harness
            .ensure_agent_id_for_agent(conversation_id)
            .map(|agent_id| agent_id.to_string())
    }

    /// Return a redacted, deterministically ordered current-session agent
    /// snapshot.
    pub fn current_agent_summaries(&self) -> Vec<InternalAgentSummary> {
        let mut summaries = self
            .harness
            .agent_runtime
            .agent_registry
            .agents
            .values()
            .filter(|agent| !agent.dispatch.terminating)
            .filter_map(|agent| {
                let agent_id = agent.identity.agent_id.clone()?;
                let role = agent
                    .identity
                    .role
                    .clone()
                    .unwrap_or_else(|| self.harness.config.selected_role.clone());
                Some(InternalAgentSummary {
                    group: self.harness.role_group_name_for_role(&role),
                    role,
                    agent_id: agent_id.to_string(),
                    state: match agent.turn.published_runtime_state {
                        tau_proto::AgentRuntimeState::Idle => InternalAgentState::Idle,
                        tau_proto::AgentRuntimeState::Running => InternalAgentState::Running,
                    },
                })
            })
            .collect::<Vec<_>>();
        summaries.extend(self.harness.pending_agent_summary_data().into_iter().map(
            |(agent_id, role)| InternalAgentSummary {
                group: self.harness.role_group_name_for_role(&role),
                agent_id,
                role,
                state: InternalAgentState::Pending,
            },
        ));
        summaries.extend(
            self.harness
                .agent_runtime
                .agent_registry
                .restored_unavailable
                .iter()
                .map(|(agent_id, role)| InternalAgentSummary {
                    group: self.harness.role_group_name_for_role(role),
                    agent_id: agent_id.to_string(),
                    role: role.to_string(),
                    state: InternalAgentState::RestoredUnavailable,
                }),
        );
        let represented = summaries
            .iter()
            .map(|summary| summary.agent_id.clone())
            .collect::<std::collections::HashSet<_>>();
        summaries.extend(
            self.harness
                .agent_runtime
                .agent_registry
                .stopped_ids
                .iter()
                .filter(|agent_id| !represented.contains(agent_id.as_str()))
                .map(|agent_id| {
                    let role = self
                        .harness
                        .session_runtime
                        .agent_store
                        .loaded_agent_started_role(agent_id)
                        .unwrap_or(&self.harness.config.selected_role)
                        .to_owned();
                    InternalAgentSummary {
                        group: self.harness.role_group_name_for_role(&role),
                        agent_id: agent_id.to_string(),
                        role,
                        state: InternalAgentState::Stopped,
                    }
                }),
        );
        summaries.sort_by(|left, right| left.agent_id.cmp(&right.agent_id));
        summaries
    }

    /// Derive the child endpoint for one still-outstanding built-in delegation.
    ///
    /// The durable extension originator supplies query correlation. Warm and
    /// cold completion therefore use the same source instead of a
    /// process-local map.
    pub fn agent_id_for_harness_start_query(&self, query_id: &str) -> Option<String> {
        self.harness
            .agent_runtime
            .agent_registry
            .pending_builtin_delegates
            .get(query_id)
            .map(ToString::to_string)
    }

    /// Start bounded runtime-dir peer-session discovery off the harness event
    /// loop.
    pub fn start_session_discovery(
        &mut self,
        conversation_id: &AgentId,
        call: &AgentToolCall,
        visible_tool_name: ToolName,
        query: Option<String>,
        limit: usize,
    ) {
        self.ensure_internal_tool_tracking(conversation_id, call, &visible_tool_name);
        let mut filter = query
            .as_deref()
            .map(|query| crate::harness::bounded_prompt_feedback_label(query, 72))
            .unwrap_or_default();
        if limit < crate::runtime_dir::SESSION_DISCOVERY_MAX_RESULTS {
            if !filter.is_empty() {
                filter.push(' ');
            }
            filter.push('≤');
            filter.push_str(&limit.to_string());
        }
        let Some(permit) = path_crate_runtime_dir::DiscoveryCallPermit::try_acquire() else {
            self.harness.finish_harness_owned_tool_with_display_error(
                conversation_id,
                call.id.clone(),
                visible_tool_name,
                call.tool_type,
                "session discovery is busy; retry later".to_owned(),
                None,
                Some(ToolUseState {
                    args: filter,
                    status: tau_proto::ToolUseStatus::Error,
                    ..Default::default()
                }),
            );
            return;
        };
        self.publish_tool_progress(
            conversation_id,
            call.id.clone(),
            visible_tool_name.clone(),
            ToolUseState {
                args: filter.clone(),
                status: tau_proto::ToolUseStatus::InProgress,
                status_text: tau_proto::PROGRESS_INDICATOR_TEXT.to_owned(),
                ..Default::default()
            },
        );
        let tx = self.harness.runtime_io.tx.clone();
        let current_session_id = self.harness.session_runtime.current_session_id.clone();
        let inter_session_policy = self.harness.peer_access(PeerDirections::Outgoing);
        let command = crate::event::SessionDiscoveryCompletedCommand {
            conversation_id: conversation_id.clone(),
            session_generation: self.harness.session_runtime.current_session_generation,
            call_id: call.id.clone(),
            tool_name: visible_tool_name,
            tool_type: call.tool_type,
            filter,
            result: CborValue::Null,
        };
        std::thread::spawn(move || {
            let snapshot = crate::runtime_dir::discover_peer_sessions_with_policy(
                query.as_deref(),
                limit,
                current_session_id.as_str(),
                permit,
                &inter_session_policy,
            );
            let sessions = snapshot
                .sessions
                .into_iter()
                .map(|session| {
                    let mut fields = vec![
                        (
                            CborValue::Text("session_id".to_owned()),
                            CborValue::Text(session.session_id),
                        ),
                        (
                            CborValue::Text("current".to_owned()),
                            CborValue::Bool(session.current),
                        ),
                    ];
                    if let Some(label) = session.project_label {
                        fields.push((
                            CborValue::Text("project".to_owned()),
                            CborValue::Text(label),
                        ));
                    }
                    CborValue::Map(fields)
                })
                .collect();
            let mut command = command;
            command.result = CborValue::Map(vec![
                (
                    CborValue::Text("sessions".to_owned()),
                    CborValue::Array(sessions),
                ),
                (
                    CborValue::Text("truncated".to_owned()),
                    CborValue::Bool(snapshot.truncated),
                ),
                (
                    CborValue::Text("scan_truncated".to_owned()),
                    CborValue::Bool(snapshot.scan_truncated),
                ),
            ]);
            let _ = tx.send(path_crate_event::HarnessEvent::Command(
                path_crate_event::HarnessCommand::SessionDiscoveryCompleted(Box::new(command)),
            ));
        });
    }

    /// Enqueue a start-agent request from an internal handler without draining.
    pub fn enqueue_start_agent_request_without_draining(
        &mut self,
        query: StartAgentRequest,
    ) -> Result<String, String> {
        self.harness
            .enqueue_internal_start_agent_request_without_draining(query)
    }

    /// Drain queued start-agent requests.
    pub fn drain_start_agent_requests(&mut self) -> Result<(), HarnessError> {
        self.harness.drain_pending_start_agent_requests()
    }

    /// Background an internal tool call with a custom placeholder and release
    /// the foreground turn after that placeholder commits.
    pub fn background_tool_call(&mut self, call_id: &ToolCallId, result: CborValue) {
        if self
            .harness
            .tool_routing
            .tool_runtime
            .tool_turn
            .begin_backgrounding(call_id)
        {
            self.harness.observe_tool_backgrounded(call_id);
            self.harness
                .publish_internal_background_placeholder(call_id, result);
        }
    }

    /// Request standalone compaction on behalf of a committed built-in tool
    /// call.
    pub fn request_agent_tool_compaction(
        &mut self,
        conversation_id: &AgentId,
        call: &AgentToolCall,
        visible_tool_name: ToolName,
        target_agent_id: Option<&tau_proto::AgentId>,
    ) -> Result<(), HarnessError> {
        self.harness.request_agent_tool_compaction(
            conversation_id,
            call,
            visible_tool_name,
            target_agent_id,
        );
        Ok(())
    }

    /// Complete a prebuilt internal tool result, routing foreground/background.
    pub fn finish_prebuilt_tool_result(&mut self, result: ToolResult) {
        self.harness.finish_prebuilt_internal_tool_result(result);
    }

    /// Complete a prebuilt internal tool error, routing foreground/background.
    pub fn finish_prebuilt_tool_error(&mut self, error: ToolError) {
        self.harness.finish_prebuilt_internal_tool_error(error);
    }

    /// Handle the built-in `wait` tool.
    pub fn handle_wait_tool_call(
        &mut self,
        conversation_id: &AgentId,
        call: &AgentToolCall,
        visible_tool_name: ToolName,
    ) -> Result<(), HarnessError> {
        self.harness
            .handle_wait_tool_call(conversation_id, call, visible_tool_name)
    }

    #[cfg(test)]
    pub(crate) fn handle_message_tool_call(
        &mut self,
        conversation_id: &AgentId,
        call: &AgentToolCall,
        visible_tool_name: ToolName,
    ) -> Result<(), HarnessError> {
        self.harness
            .handle_message_tool_call(conversation_id, call, visible_tool_name)
    }

    /// Resolve a committed `ToolStarted` event for an internal tool.
    pub fn internal_started_call(
        &mut self,
        started: &tau_proto::ToolStarted,
    ) -> Option<(AgentId, AgentToolCall, ToolName)> {
        let cid = self
            .harness
            .tool_routing
            .tool_runtime
            .tool_agents
            .get(&started.call_id)
            .or_else(|| {
                self.harness
                    .tool_routing
                    .tool_runtime
                    .peer_internal_tool_agents
                    .get(&started.call_id)
            })?
            .clone();
        let pending = self
            .harness
            .tool_routing
            .tool_runtime
            .pending_tools
            .get(&started.call_id)?;
        let internal_name = pending.internal_name.clone();
        let tool_type = pending.tool_type;
        let visible_name = pending.name.clone();
        #[cfg(test)]
        record_internal_tool_dispatch_work(|work| work.argument_clones += 1);
        let call = AgentToolCall {
            call_ref: self.harness.wait_tool_call_ref(&cid, &started.call_id),
            id: started.call_id.clone(),
            name: internal_name,
            tool_type,
            arguments: started.arguments.clone(),
        };
        Some((cid, call, visible_name))
    }

    /// Resolve a committed internal-tool start only when its validated runtime
    /// owner is the calling model agent.
    pub fn agent_owned_internal_started_call(
        &mut self,
        started: &tau_proto::ToolStarted,
    ) -> Option<AgentOwnedInternalToolCall> {
        let runtime = &self.harness.tool_routing.tool_runtime;
        let exec_prompt = if runtime.tool_agents.contains_key(&started.call_id) {
            None
        } else {
            let cid = runtime.peer_internal_tool_agents.get(&started.call_id)?;
            Some(
                self.harness
                    .exec_agent_owned_prompt(&started.call_id, &started.tool_name, cid)?
                    .clone(),
            )
        };
        let (cid, call, visible_name) = self.internal_started_call(started)?;
        Some(AgentOwnedInternalToolCall {
            exec_prompt,
            conversation_id: cid,
            call,
            visible_tool_name: visible_name,
        })
    }

    /// Dispatch a route start by its tracked internal name and authenticated
    /// owner.
    pub fn try_handle_channel_route(&mut self, started: &tau_proto::ToolStarted) -> bool {
        let internal = self
            .harness
            .tool_routing
            .tool_runtime
            .pending_tools
            .get(&started.call_id)
            .map(|pending| pending.internal_name.as_str());
        let native = internal == Some("channel_action")
            || internal == Some("message")
                && tau_proto::cbor_text_field(&started.arguments, "recipient_id")
                    .is_some_and(|s| crate::Harness::native_message_address(&s));
        if !native && !matches!(internal, Some("session_connect" | "route")) {
            return false;
        }
        let Some((cid, call, visible)) = self.internal_started_call(started) else {
            return true;
        };
        if self
            .harness
            .live_internal_call_owner(&call.id, call.name.as_str())
            != Some(&cid)
        {
            let reason = if native {
                "native dispatch requires an agent-owned call"
            } else {
                "route requires an agent-owned call"
            };
            self.finish_tool_with_error(
                &cid,
                call.id,
                visible,
                call.tool_type,
                reason.into(),
                None,
            );
        } else if native {
            self.harness.run_outbound_call(&cid, &call, visible);
        } else if call.name.as_str() == "session_connect" {
            self.harness.session_connect_control(&cid, &call, visible);
        } else {
            self.harness.channel_route_control(&cid, &call, visible);
        }
        true
    }

    /// Apply an agent-owned status report and return its accepted display
    /// state.
    pub fn apply_status_tool(
        &mut self,
        owner: &AgentOwnedInternalToolCall,
        state: &str,
        description: String,
    ) -> Result<ToolUseState, String> {
        if owner.call().name.as_str() != "status" {
            return Err("expected an agent-owned status call".to_owned());
        }
        self.harness
            .apply_status_control(owner.conversation_id(), state, description)
    }

    /// Request attention from an agent-owned call and return its accepted
    /// display state.
    pub fn apply_attention_tool(
        &mut self,
        owner: &AgentOwnedInternalToolCall,
        reason: &str,
    ) -> Result<ToolUseState, String> {
        if owner.call().name.as_str() != "request_attention" {
            return Err("expected an agent-owned request_attention call".to_owned());
        }
        self.harness
            .apply_attention_control(owner.conversation_id(), reason)
    }

    /// Queue a live agent-owned snippet on its isolated VM.
    pub(crate) fn submit_exec(
        &mut self,
        owner: AgentOwnedInternalToolCall,
        args: &tau_proto::CborValue,
    ) -> Result<(), &'static str> {
        self.harness.submit_exec(owner, args)
    }

    /// Admit a trace read using only this harness's immutable session identity
    /// and policy.
    pub(crate) fn submit_trace_export(
        &mut self,
        owner: AgentOwnedInternalToolCall,
        args: crate::trace_export::Arguments,
    ) -> Result<(), tau_proto::BlobError> {
        let h = &mut self.harness;
        if h.session_runtime.storage_mode.is_memory_only() || !owner.live_trace_call(h) {
            return Err(tau_proto::BlobError::Unavailable);
        }
        use crate::trace_export::Arguments;
        let edges = match &args {
            Arguments::Summary {
                agent_id,
                descendants: true,
                ..
            } => h
                .summary_creator_edges(agent_id)
                .ok_or(tau_proto::BlobError::Unavailable)?,
            _ => Vec::new(),
        };
        let settings = &h.config.accepted_harness_settings;
        let limit = settings.blob_limits.stored_bytes;
        h.runtime_io
            .blob_worker(&h.session_runtime.state_dir, limit)?
            .submit_trace(crate::trace_export::Request {
                owner,
                args,
                edges,
                agents_dir: h.session_runtime.agent_store.agents_dir().to_owned(),
                session: h.session_runtime.current_session_id.clone(),
                reader_root: h.session_runtime.project_root.clone(),
                policy: settings.agent_history.trace_export.clone(),
                limit: limit.get() as usize,
            })
    }

    /// Return authoritative self metadata for an agent-owned internal tool
    /// call.
    ///
    /// Returns `None` unless the owner still correlates to its prompt-start
    /// fact and that fact has captured model parameters. Identity, session,
    /// model, and effort come from this frozen prompt ownership; work
    /// status is read at call time from the current loaded-agent reducer.
    pub(crate) fn self_info(&self, owner: &AgentOwnedInternalToolCall) -> Option<InternalSelfInfo> {
        let agent = self
            .harness
            .agent_runtime
            .agent_registry
            .agents
            .get(owner.conversation_id())?;
        let agent_id = agent.identity.agent_id.clone()?;
        let prompt_id = owner.exec_prompt.as_ref().or_else(|| {
            self.harness
                .prompt_coordination
                .prompt_runtime
                .tool_call_prompt(&owner.call().id)
        })?;
        let started = self
            .harness
            .session_runtime
            .agent_store
            .agent(agent_id.as_str())?
            .prompt_started(prompt_id)?;
        let model_params = started.model_params?;
        let model_info = self.harness.provider_model_info(&started.model);
        let input_token_limit = model_info.map(tau_proto::ProviderModelInfo::input_token_limit);
        let context_applies = agent.execution.context_usage_model.as_ref() == Some(&started.model)
            && self.harness.context_usage_baseline_applies(agent);
        let context = InternalSelfContext {
            input_tokens: context_applies
                .then_some(agent.execution.context_input_tokens)
                .flatten(),
            cached_tokens: context_applies
                .then_some(agent.execution.context_cached_tokens)
                .flatten(),
            context_window: model_info.map(|info| info.context_window),
            input_token_limit,
        };
        let role_name = self.harness.role_name_for_agent(agent);
        let role = self.harness.config.available_roles.get(&role_name);
        let compaction = self
            .harness
            .self_compaction_info(&started.model, model_info, role);
        let provider_quota = self.harness.self_provider_quota_info(&started.model);
        let session_dir = self
            .harness
            .session_runtime
            .storage_mode
            .is_durable()
            .then(|| {
                self.harness
                    .session_runtime
                    .store
                    .sessions_dir()
                    .join(agent.identity.session_id.as_str())
            });
        Some(InternalSelfInfo {
            extensions: self.harness.self_extension_info(),
            agent_id,
            session_id: agent.identity.session_id.clone(),
            session_dir,
            model: started.model.clone(),
            effort: model_params.effort,
            context,
            compaction,
            provider_quota,
            work_status: WorkStatusSnapshot::new(
                agent.turn.work_status.phase(),
                agent.turn.work_status.title().map(ToOwned::to_owned),
            )
            .expect("harness work status is canonical"),
        })
    }

    /// Bind the shutdown effect to this agent tool's eventual committed result.
    pub(crate) fn prepare_agent_shutdown(
        &mut self,
        owner: &AgentOwnedInternalToolCall,
    ) -> Result<(), &'static str> {
        self.harness
            .prepare_agent_shutdown(owner.conversation_id(), &owner.call().id)
    }

    /// Dispatch a hidden activating background-completion prompt synchronously.
    #[cfg(test)]
    pub(crate) fn dispatch_test_background_completion(
        &mut self,
        agent_id: &str,
        text: String,
    ) -> Result<(), HarnessError> {
        let cid = self
            .harness
            .agent_runtime
            .agent_registry
            .agent_routes
            .get(agent_id)
            .cloned()
            .ok_or_else(|| HarnessError::Participant(format!("unknown test agent `{agent_id}`")))?;
        self.harness.dispatch_prompt_for_agent(
            &cid,
            path_crate_agent::PendingPrompt::activating_background_completion(text),
        )
    }

    /// Let a lifecycle test drive a provider response during synchronous
    /// internal result delivery, before its enclosing delegate-finalization
    /// frame returns.
    #[cfg(test)]
    pub(crate) fn with_test_harness(
        &mut self,
        drive: impl FnOnce(&mut Harness) -> Result<(), HarnessError>,
    ) -> Result<(), HarnessError> {
        drive(self.harness)
    }

    /// Ensure the harness tracks an internal tool call before it completes.
    pub fn ensure_internal_tool_tracking(
        &mut self,
        conversation_id: &AgentId,
        call: &AgentToolCall,
        visible_tool_name: &ToolName,
    ) {
        self.harness
            .ensure_harness_owned_tool_tracking(conversation_id, call, visible_tool_name);
    }

    /// Complete an internal tool call with a final text result.
    pub fn finish_tool_with_result(
        &mut self,
        conversation_id: &AgentId,
        call_id: tau_proto::ToolCallId,
        tool_name: ToolName,
        tool_type: tau_proto::ToolType,
        result: String,
        details: Option<tau_proto::CborValue>,
    ) {
        self.harness.finish_harness_owned_tool_with_result(
            conversation_id,
            call_id,
            tool_name,
            tool_type,
            result,
            details,
        );
    }

    /// Publish provider-owned display state for an in-flight internal tool.
    ///
    /// See the [tool status line
    /// guidelines](tau_proto::ToolUseState#tool-status-line-guidelines).
    pub fn publish_tool_progress(
        &mut self,
        conversation_id: &AgentId,
        call_id: ToolCallId,
        tool_name: ToolName,
        mut display: ToolUseState,
    ) {
        display.parent_call_id = self.harness.exec_child_parent_call_id(&call_id);
        self.harness.publish_for_agent(
            conversation_id,
            Event::ToolProgress(ToolProgress {
                call_id,
                tool_name,
                message: None,
                progress: None,
                display: Some(display),
            }),
        );
    }

    /// Complete an internal tool call with a final structured result.
    ///
    /// See the [tool status line
    /// guidelines](tau_proto::ToolUseState#tool-status-line-guidelines).
    pub fn finish_tool_with_cbor_result(
        &mut self,
        conversation_id: &AgentId,
        call_id: tau_proto::ToolCallId,
        tool_name: ToolName,
        tool_type: tau_proto::ToolType,
        result: tau_proto::CborValue,
        display: Option<ToolUseState>,
    ) {
        self.harness.finish_harness_owned_tool_with_cbor_result(
            conversation_id,
            call_id,
            tool_name,
            tool_type,
            result,
            display,
        );
    }

    /// Complete an internal tool call with a final error.
    pub fn finish_tool_with_error(
        &mut self,
        conversation_id: &AgentId,
        call_id: tau_proto::ToolCallId,
        tool_name: ToolName,
        tool_type: tau_proto::ToolType,
        message: String,
        details: Option<tau_proto::CborValue>,
    ) {
        self.harness.finish_harness_owned_tool_with_error(
            conversation_id,
            call_id,
            tool_name,
            tool_type,
            message,
            details,
        );
    }

    /// Complete an internal tool call with a final displayed error.
    ///
    /// See the [tool status line
    /// guidelines](tau_proto::ToolUseState#tool-status-line-guidelines).
    #[allow(clippy::too_many_arguments)]
    pub fn finish_tool_with_display_error(
        &mut self,
        conversation_id: &AgentId,
        call_id: tau_proto::ToolCallId,
        tool_name: ToolName,
        tool_type: tau_proto::ToolType,
        message: String,
        details: Option<tau_proto::CborValue>,
        display: Option<ToolUseState>,
    ) {
        self.harness.finish_harness_owned_tool_with_display_error(
            conversation_id,
            call_id,
            tool_name,
            tool_type,
            message,
            details,
            display,
        );
    }

    /// Return true when a tool call is still tracked as running.
    pub fn is_running_tool_call(&self, target_call_id: &ToolCallId) -> bool {
        self.harness.is_running_tool_call(target_call_id)
    }

    /// Return true when a running tool call owned by `conversation_id` is known
    /// to accept the generic event-log cancellation request used by the
    /// `cancel` tool.
    pub fn is_running_cancellable_tool_call_for(
        &self,
        conversation_id: &AgentId,
        target_call_id: &ToolCallId,
    ) -> bool {
        self.harness
            .is_running_cancellable_tool_call_for(conversation_id, target_call_id)
    }

    /// Return true when this harness saw the caller's tool call reach a
    /// terminal state.
    pub fn is_completed_tool_call_for(
        &self,
        conversation_id: &AgentId,
        target_call_id: &ToolCallId,
    ) -> bool {
        self.harness
            .is_completed_tool_call_for(conversation_id, target_call_id)
    }

    /// Submit an immediate cancellation schedule for an owned running call.
    pub fn publish_tool_cancel_request_for(
        &mut self,
        conversation_id: &AgentId,
        cancel_call: Option<tau_proto::ToolCallRef>,
        target_call_id: ToolCallId,
    ) -> Result<(), String> {
        self.harness
            .publish_tool_cancel_request_for(conversation_id, cancel_call, target_call_id)
    }

    /// Replace an owned call's live cancellation deadline, completing the
    /// internal cancel invocation only after the scheduling event commits.
    pub fn schedule_tool_cancellation_for(
        &mut self,
        conversation_id: &AgentId,
        call: &AgentToolCall,
        visible_tool_name: ToolName,
        target_call_id: ToolCallId,
        timeout: u64,
    ) -> Result<(), String> {
        self.harness.schedule_tool_cancellation_for(
            conversation_id,
            call,
            visible_tool_name,
            target_call_id,
            timeout,
        )
    }

    /// Cancel a start-agent request owned by an internal tool handler.
    pub fn cancel_start_agent_request(
        &mut self,
        query_id: &str,
        target_call_id: &ToolCallId,
        suppress_background_completion_prompt: bool,
    ) -> Result<(), String> {
        self.harness.cancel_start_agent_request(
            query_id,
            target_call_id,
            suppress_background_completion_prompt,
        )
    }

    /// Decide one retained review as canonical main. Durable decision and
    /// delivery callbacks finish the tool, including retained-receipt retries.
    pub fn decide_peer_review(
        &mut self,
        conversation_id: &AgentId,
        source: tau_proto::PeerMessageReviewReference,
        action: tau_proto::PeerMessageReviewAction,
        call_id: ToolCallId,
        tool_name: ToolName,
        tool_type: tau_proto::ToolType,
    ) -> Result<(), String> {
        self.harness.decide_peer_review(
            conversation_id,
            source,
            action,
            call_id,
            tool_name,
            tool_type,
        )
    }

    /// Publish an agent-to-agent message from a conversation.
    pub fn publish_agent_message(
        &mut self,
        conversation_id: &AgentId,
        recipient_id: String,
        message: String,
        delivery_delay: Option<std::time::Duration>,
    ) -> Result<tau_proto::AgentMessageId, String> {
        self.harness.publish_agent_delivery_with_advice(
            conversation_id,
            recipient_id,
            message.into(),
            tau_proto::AgentMessageKind::Message,
            delivery_delay,
        )
    }

    /// Send a single final response to a live local CLI endpoint.
    pub fn publish_cli_response(&mut self, recipient: &str, message: String) -> Result<(), String> {
        self.harness.publish_cli_response(recipient, message)
    }

    /// Return the harness's active session id.
    pub fn current_session_id(&self) -> tau_proto::SessionId {
        self.harness.session_runtime.current_session_id.clone()
    }

    /// Resolve and publish one bare message through this session's entrypoint.
    #[allow(clippy::too_many_arguments)]
    pub fn publish_local_peer_message(
        &mut self,
        conversation_id: &AgentId,
        message: String,
        call_id: ToolCallId,
        tool_name: ToolName,
        tool_type: tau_proto::ToolType,
        display: tau_proto::ToolUseState,
        delivery_delay: Option<std::time::Duration>,
    ) -> Result<(), String> {
        self.harness.publish_peer_entrypoint_message_from_agent(
            conversation_id,
            message.into(),
            call_id,
            tool_name,
            tool_type,
            display,
            delivery_delay,
        )
    }

    /// Publish an external message and arrange asynchronous tool completion.
    #[allow(clippy::too_many_arguments)]
    pub fn publish_external_agent_message(
        &mut self,
        conversation_id: &AgentId,
        recipient_session_id: tau_proto::SessionId,
        recipient: tau_proto::ExternalAgentMessageRecipient,
        message: String,
        call_id: ToolCallId,
        tool_name: ToolName,
        tool_type: tau_proto::ToolType,
        details: CborValue,
        delivery_delay: Option<std::time::Duration>,
    ) -> Result<(), String> {
        self.harness.publish_external_agent_message_from_agent(
            conversation_id,
            recipient_session_id,
            recipient,
            message.into(),
            tau_proto::AgentMessageKind::Message,
            Some(crate::harness::ExternalMessageToolCompletion {
                conversation_id: conversation_id.clone(),
                session_generation: self.harness.session_runtime.current_session_generation,
                call_id,
                tool_name,
                tool_type,
                details,
            }),
            delivery_delay,
        )
    }

    /// Publish an agent-to-agent message by public sender and recipient ids.
    pub fn publish_agent_message_from_agent_ids(
        &mut self,
        sender_agent_id: &str,
        recipient_id: String,
        message: String,
    ) -> Result<tau_proto::AgentMessageId, String> {
        let sender_cid = self.sender_conversation_id(sender_agent_id)?;
        self.harness
            .publish_agent_message_from_agent(&sender_cid, recipient_id, message.into())
    }

    /// Publish an `agent_watch` response notification by public sender and
    /// recipient ids.
    pub fn publish_agent_watch_response_from_agent_ids(
        &mut self,
        sender_agent_id: &str,
        recipient_id: String,
        message: String,
    ) -> Result<(), String> {
        let sender_cid = self.sender_conversation_id(sender_agent_id)?;
        self.harness
            .publish_agent_watch_response_from_agent(&sender_cid, recipient_id, message)
    }

    /// Atomically validate self-watch, target lifecycle, and acyclic topology,
    /// then mutate a watch relation.
    ///
    /// The topology mutation and endpoint lifecycle rules are specified by
    /// `SPEC-agent-watch`.
    ///
    /// Self-watch fails first. Enabling then requires a live target and rejects
    /// only a genuinely new edge that would close a directed cycle, before any
    /// watch mutation or event publication. Re-enabling retains established
    /// snapshot behavior. Disabling bypasses lifecycle and cycle analysis and
    /// is idempotent, including for stopped or unknown target ids. See
    /// `GATE-agent-watch-acyclic-topology`.
    pub fn try_set_agent_watch(
        &mut self,
        watcher_id: &str,
        watched_agent_id: &str,
        enable: bool,
        cause: tau_proto::AgentWatchUpdateCause,
    ) -> Result<(), String> {
        self.harness
            .try_set_agent_watch(watcher_id, watched_agent_id, enable, cause)
    }

    /// Return public watcher ids currently watching `watched_agent_id`.
    pub fn watchers_for_agent(&self, watched_agent_id: &str) -> Vec<String> {
        self.harness.watchers_for_agent(watched_agent_id)
    }

    /// Return the sanitized current provider status for a watched agent.
    pub fn agent_watch_provider_status_summary(&self, watched_agent_id: &str) -> Option<String> {
        self.harness
            .agent_watch_provider_status_summary(watched_agent_id)
    }

    /// Prune a stale watch relationship after notification delivery failed.
    pub fn prune_agent_watch(&mut self, watcher_id: &str, watched_agent_id: &str) {
        self.harness.prune_agent_watch(watcher_id, watched_agent_id);
    }

    fn sender_conversation_id(&self, sender_agent_id: &str) -> Result<AgentId, String> {
        self.harness
            .agent_runtime
            .agent_registry
            .agent_routes
            .get(sender_agent_id)
            .cloned()
            .ok_or_else(|| format!("unknown message sender: `{sender_agent_id}`"))
    }

    /// Return true when a public agent id is known to this harness, even if
    /// stopped.
    pub fn is_known_agent_id(&self, agent_id: &str) -> bool {
        !matches!(
            self.harness.agent_message_recipient_status(agent_id),
            crate::harness::AgentMessageRecipientStatus::Unknown
        )
    }
}

impl Harness {
    /// Install the reserved intrinsic handlers before all supplied handlers,
    /// then register every internal tool spec in that order.
    ///
    /// Registration reserves names independently of tool visibility; role
    /// grants determine which agents can use opt-in tools. A supplied handler
    /// that claims any reserved name is excluded completely, so it cannot
    /// register other specs or observe committed events.
    pub fn install_internal_tool_handlers(&mut self, mut handlers: InternalToolHandlers) {
        let mut reserved_names = vec![
            ToolName::new(crate::trace_export::NAME),
            ToolName::new(crate::trace_export::SUMMARY),
            ToolName::new(crate::self_info_tool::SELF_INFO_TOOL_NAME),
            ToolName::new(crate::shutdown_tool::SHUTDOWN_TOOL_NAME),
        ];
        let reserve_exec = self
            .config
            .accepted_harness_settings
            .startup
            .codemode
            .reserves_exec();
        if reserve_exec {
            reserved_names.push(ToolName::new(crate::codemode::NAME));
        }
        handlers.retain(|handler| !reserved_names.iter().any(|name| handler.handles(name)));
        if reserve_exec {
            handlers.insert(0, crate::codemode::handler());
        }
        handlers.insert(0, crate::trace_export::handler());
        handlers.insert(0, crate::shutdown_tool::handler());
        handlers.insert(0, crate::self_info_tool::handler());
        self.tool_routing.internal_tool_handlers = handlers;
        self.tool_routing.hidden_internal_tools.clear();
        for handler in &self.tool_routing.internal_tool_handlers {
            for spec in handler.tool_specs() {
                if handler.hide_from_model(&spec.name) {
                    self.tool_routing
                        .hidden_internal_tools
                        .insert(spec.name.clone());
                }
                self.tool_routing.registry.register_internal_with_metadata(
                    crate::harness::harness_connection_id(),
                    tau_core::ToolRegistration {
                        tool_group: handler.tool_group(&spec.name),
                        prompt_fragment: handler.tool_prompt_fragment(&spec.name),
                        tool: spec,
                    },
                );
            }
        }
    }

    pub(crate) fn dispatch_internal_tool_event(
        &mut self,
        event: &Event,
    ) -> Result<(), HarnessError> {
        let handlers = match event {
            Event::ToolStarted(started) if self.dispatch_discovery(started) => return Ok(()),
            Event::ToolStarted(started) => {
                let Some(internal_name) = self
                    .tool_routing
                    .tool_runtime
                    .pending_tools
                    .get(&started.call_id)
                    .map(|pending| &pending.internal_name)
                else {
                    return Ok(());
                };
                self.tool_routing
                    .internal_tool_handlers
                    .iter()
                    .filter(|handler| {
                        #[cfg(test)]
                        record_internal_tool_dispatch_work(|work| {
                            work.ownership_predicate_visits += 1;
                        });
                        handler.handles(internal_name)
                    })
                    .cloned()
                    .collect()
            }
            _ => self.tool_routing.internal_tool_handlers.clone(),
        };
        for handler in handlers {
            #[cfg(test)]
            record_internal_tool_dispatch_work(|work| work.handler_invocations += 1);
            let mut host = InternalToolHost::new(self);
            handler.handle_event(&mut host, event)?;
        }
        Ok(())
    }
}
