//! Owns prompt dispatch preparation and provider-visible materialization.
//!
//! This boundary preserves system-template gating and the committed compaction
//! window authority described by `SPEC-compaction-and-context-recovery`.

use tau_config::settings::{Codemode, CodemodeSelection, Interpreter};

use super::catalog_window::{CatalogWindow, ExecCatalog, ExecCatalogEntry};
use super::prompt_discovery_render::PromptRenderMetadata;
#[cfg(test)]
use super::prompt_materialization_timing::note_count_work;
use super::prompt_materialization_timing::{
    MaterializationCounts, MaterializationStage, PromptMaterializationTiming, stage_start,
};
use super::subagents_tool::WAIT_TOOL_NAME;
use super::*;
use crate::codemode::OutputMode;

mod tool_backing;
use tool_backing::{RankedBacking, select_backing, select_ordinary_backings};

/// Unlike other tool guidance, exec guidance depends on the resolved route.
fn tool_prompt_fragment(
    provider: &tau_core::ToolProvider,
    selection: CodemodeSelection,
) -> Option<PromptFragment> {
    if selection.mode != Codemode::Disabled
        && provider.kind == tau_core::ToolProviderKind::Internal
        && provider.tool.name.as_str() == crate::codemode::NAME
    {
        Some(crate::codemode::prompt_fragment(selection))
    } else {
        provider.prompt_fragment.clone()
    }
}

/// Determine whether the effective surface can reach the exec catalog.
fn has_exec_tool(specs: &[tau_proto::ToolSpec]) -> bool {
    specs
        .iter()
        .any(|spec| spec.name.as_str() == crate::codemode::NAME)
}

/// No provider received this prompt. Preserve the exact local failure without
/// attributing response identity, usage, or any billable work to the provider.
pub(super) fn undelivered_response(
    agent_prompt_id: AgentPromptId,
    agent_id: AgentId,
    originator: tau_proto::PromptOriginator,
    message: String,
    kind: tau_proto::ProviderFailureKind,
) -> ProviderResponseFinished {
    ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        agent_prompt_id,
        agent_id,
        originator,
        output_items: Vec::new(),
        stop_reason: ProviderStopReason::Error,
        error: Some(message),
        failure_kind: Some(kind),
        context_limit_telemetry: None,
        interrupted_retry: false,
        accepted_trailer_text: Vec::new(),
        full_tool_call_displays: Vec::new(),
        streamed_tool_items: Vec::new(),
        final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
        recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        usage: None,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        compaction_input_bytes: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
        error_category: None,
        automatic_compaction_decision: None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,
    }
}

#[cfg(test)]
thread_local! {
    static DISPATCH_PROVIDER_SORT_COUNT: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

#[cfg(test)]
#[path = "prompt_materialization_web_tools_tests.rs"]
mod web_tools_tests;

/// Logical web operation selected independently at prompt materialization.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LogicalWebOperation {
    /// Search for web sources.
    Search,
    /// Fetch one caller-selected page.
    Fetch,
}

impl LogicalWebOperation {
    /// Stable diagnostic name.
    const fn as_str(self) -> &'static str {
        match self {
            Self::Search => "search",
            Self::Fetch => "fetch",
        }
    }

    /// Required model-visible tool alias.
    const fn model_alias(self) -> &'static str {
        match self {
            Self::Search => "web_search",
            Self::Fetch => "web_fetch",
        }
    }

    /// Neutral operation metadata tag.
    const fn operation_tag(self) -> &'static str {
        match self {
            Self::Search => tau_proto::WEB_SEARCH_TOOL_TAG,
            Self::Fetch => tau_proto::WEB_FETCH_TOOL_TAG,
        }
    }

    /// Required domain-enforcement metadata tag.
    const fn enforcement_tag(self) -> &'static str {
        match self {
            Self::Search => tau_proto::WEB_PROVIDER_FILTER_DOMAIN_ENFORCEMENT_TAG,
            Self::Fetch => tau_proto::WEB_REQUESTED_TARGET_DOMAIN_ENFORCEMENT_TAG,
        }
    }
}

/// Result of compiling logical web policy against one exact route.
struct CompiledWebTools {
    /// Selected provider-hosted definitions.
    hosted_tools: Vec<tau_proto::HostedToolDefinition>,
    /// Independently authorized external choice beside native search.
    external_alias: Option<ToolName>,
    /// Selected ordinary internal tool names.
    retained_tools: HashSet<ToolName>,
    /// Hidden policy for selected ordinary tools.
    invocation_policies: HashMap<ToolName, tau_proto::ToolInvocationPolicy>,
}

/// Match the one explicit provider-relative template against exact names only.
fn declared_web_tool(policy: &tau_config::WebToolsPolicy, spec: &tau_proto::ToolSpec) -> bool {
    policy.declared_tool_names().any(|name| {
        name == &spec.name
            || (name.as_str() == tau_proto::StandaloneSearch::TOOL && is_standalone(spec))
    })
}

fn is_standalone(spec: &tau_proto::ToolSpec) -> bool {
    spec.provider_scope
        .as_ref()
        .is_some_and(|scope| tau_proto::StandaloneSearch::tool_name(scope) == spec.name)
}

fn suppress_declared_web_candidates(
    policy: &tau_config::WebToolsPolicy,
    specs: &mut Vec<tau_proto::ToolSpec>,
) {
    specs.retain(|spec| !declared_web_tool(policy, spec));
}

fn is_managed_logical_web_backing(
    policy: &tau_config::WebToolsPolicy,
    operation: LogicalWebOperation,
    spec: &tau_proto::ToolSpec,
) -> bool {
    spec.tool_type == tau_proto::ToolType::Function
        && spec
            .model_visible_name
            .as_ref()
            .unwrap_or(&spec.name)
            .as_str()
            == operation.model_alias()
        && spec
            .tags
            .iter()
            .any(|tag| tag.as_str() == operation.operation_tag())
        && (policy.allowed_domains().is_none()
            || spec
                .tags
                .iter()
                .any(|tag| tag.as_str() == operation.enforcement_tag()))
}

fn project_compiled_web_tools(
    policy: &tau_config::WebToolsPolicy,
    compiled: &CompiledWebTools,
    specs: &mut Vec<tau_proto::ToolSpec>,
) -> Result<(), ToolName> {
    if compiled.external_alias.is_some()
        && specs.iter().any(|spec| {
            spec.model_visible_name
                .as_ref()
                .unwrap_or(&spec.name)
                .as_str()
                == "web_search_external"
        })
    {
        return Err(ToolName::new("web_search_external"));
    }
    specs.retain_mut(|spec| {
        if compiled.external_alias.as_ref() == Some(&spec.name) {
            spec.model_visible_name = Some(ToolName::new("web_search_external"));
        }
        compiled.retained_tools.contains(&spec.name)
            || !declared_web_tool(policy, spec)
                && ![LogicalWebOperation::Search, LogicalWebOperation::Fetch]
                    .into_iter()
                    .any(|operation| is_managed_logical_web_backing(policy, operation, spec))
    });
    Ok(())
}

fn hosted_web_search_collides(
    hosted_tools: &[tau_proto::HostedToolDefinition],
    specs: &[tau_proto::ToolSpec],
) -> bool {
    !hosted_tools.is_empty()
        && specs.iter().any(|spec| {
            spec.model_visible_name
                .as_ref()
                .unwrap_or(&spec.name)
                .as_str()
                == "web_search"
        })
}

/// Fully compiled provider-visible prompt surface.
pub(super) struct MaterializedPromptSurface {
    /// Effective nested declarations before applying the window baseline.
    exec_catalog: ExecCatalog,
    /// Original render inputs retained without repeating one-shot accounting.
    pub(super) discovery_render: super::prompt_discovery_render::PromptDiscoveryRender,
    /// Media grants selected alongside the template capabilities.
    media_grants: super::prompt_discovery_render::MediaGrants,
    /// Selected grant identities for live outbound checks only; never frozen.
    route_backings: Vec<tau_proto::ToolSpec>,
    /// Authorized and selected ordinary tool metadata.
    tool_specs: Vec<tau_proto::ToolSpec>,
    /// Whether this prompt accepts status trailers under its effective role
    /// policy.
    status_enabled: bool,
    /// Whether the originating role enabled explicit attention requests.
    attention_enabled: bool,
    /// Provider-facing ordinary tool definitions.
    tool_definitions: Vec<ToolDefinition>,
    /// Provider-facing hosted tool definitions.
    hosted_tools: Vec<tau_proto::HostedToolDefinition>,
    /// Hidden policies for ordinary invocations.
    invocation_policies: HashMap<ToolName, tau_proto::ToolInvocationPolicy>,
    /// Rendered system prompt based on the selected surface.
    system_prompt: String,
    /// Optional reusable prefix in that same render.
    reusable_system_prompt_bytes: Option<usize>,
    /// Prompt-owned context-size alerts rendered from the same dynamic
    /// template inputs as prompt fragments.
    context_size_alerts: BTreeMap<String, tau_config::settings::ContextSizeAlert>,
}

/// System prompt and advisory alerts rendered from one exact template-input
/// snapshot.
struct RenderedRolePrompt {
    /// Effective nested declarations before applying the window baseline.
    exec_catalog: ExecCatalog,
    /// Complete rendered system prompt.
    system_prompt: String,
    /// Optional reusable prefix in that same render.
    reusable_system_prompt_bytes: Option<usize>,
    /// Enabled alerts whose rendered messages are not whitespace-only.
    context_size_alerts: BTreeMap<String, tau_config::settings::ContextSizeAlert>,
}

impl MaterializedPromptSurface {
    /// Splits the provider-visible tool surface into ordinary and hosted
    /// definitions for developer introspection.
    pub(super) fn into_tool_surface(
        self,
    ) -> (
        Vec<tau_proto::ToolDefinition>,
        Vec<tau_proto::HostedToolDefinition>,
    ) {
        (self.tool_definitions, self.hosted_tools)
    }
}

/// Reset the deterministic dispatch provider-sort work counter.
#[cfg(test)]
pub(super) fn reset_dispatch_provider_sort_count() {
    DISPATCH_PROVIDER_SORT_COUNT.set(0);
}

/// Return the dispatch provider-sort work count for the current test.
#[cfg(test)]
pub(super) fn dispatch_provider_sort_count() -> usize {
    DISPATCH_PROVIDER_SORT_COUNT.get()
}

/// Prompt-surface preparation failure that preserves duplicate-tool diagnostics
/// separately from template rendering failures.
#[derive(Debug)]
pub(super) enum PromptSurfaceError {
    /// Duplicate provider-visible tool name in the effective snapshot.
    DuplicateToolName(String),
    /// Strict Handlebars rendering failure.
    Render(handlebars::RenderError),
    /// Logical web policy required a capability unavailable on the exact route.
    WebUnavailable(String),
    /// Required role tools were withheld from this actual agent's surface.
    RequiredToolsUnavailable(String),
}

/// Count serialized JSON bytes without retaining schema content.
fn serialized_json_len(value: &serde_json::Value) -> usize {
    #[cfg(test)]
    note_count_work();
    struct ByteCounter(usize);

    impl std::io::Write for ByteCounter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(bytes.len());
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut counter = ByteCounter(0);
    serde_json::to_writer(&mut counter, value).map_or(0, |()| counter.0)
}

/// Compile role policy against one exact route and one authorized tool
/// snapshot.
fn compile_web_tools(
    policy: &tau_config::WebToolsPolicy,
    model: &tau_proto::ProviderModelInfo,
    specs: &[tau_proto::ToolSpec],
) -> Result<CompiledWebTools, String> {
    compile_web_tools_inner(policy, Some(model), specs, true).map_err(|operation| {
        format!(
            "logical web {} is unavailable for exact route `{}`",
            operation.as_str(),
            model.id,
        )
    })
}

fn compile_provisional_web_tools(
    policy: &tau_config::WebToolsPolicy,
    specs: &[tau_proto::ToolSpec],
) -> CompiledWebTools {
    compile_web_tools_inner(policy, None, specs, false)
        .expect("provisional web compilation never enforces unavailable policy")
}

/// Only the named, enabled external candidate can remain as a second choice.
fn external_search<'a>(
    policy: &'a tau_config::WebToolsPolicy,
    specs: &[tau_proto::ToolSpec],
) -> Option<&'a ToolName> {
    let (
        _,
        tau_config::WebToolCandidate::Tool {
            enable: true, tool, ..
        },
    ) = policy
        .search()
        .candidates()
        .find(|(name, _)| *name == "external")?
    else {
        return None;
    };
    specs
        .iter()
        .any(|spec| {
            spec.name == *tool
                && spec.provider_scope.is_none()
                && is_managed_logical_web_backing(policy, LogicalWebOperation::Search, spec)
        })
        .then_some(tool)
}

/// Standalone is a scoped ordinary candidate. The native policy controls
/// access for both paths, but a hosted capability cannot grant this one.
fn standalone_candidate(
    policy: &tau_config::WebToolsPolicy,
    model: Option<&tau_proto::ProviderModelInfo>,
    specs: &[tau_proto::ToolSpec],
) -> Option<(ToolName, tau_proto::StandaloneSearch)> {
    let model = model?;
    if !model
        .tags
        .iter()
        .any(|tag| tag.as_str() == tau_proto::StandaloneSearch::MODEL_TAG)
    {
        return None;
    }
    let (
        _,
        tau_config::WebToolCandidate::ModelProvider {
            enable: true,
            access,
            context_size,
            ..
        },
    ) = policy
        .search()
        .candidates()
        .find(|(name, _)| *name == "native")?
    else {
        return None;
    };
    let spec = specs.iter().find(|spec| {
        spec.provider_scope.as_ref() == Some(&model.id.provider)
            && is_standalone(spec)
            && is_managed_logical_web_backing(policy, LogicalWebOperation::Search, spec)
    })?;
    Some((
        spec.name.clone(),
        tau_proto::StandaloneSearch {
            model: model.id.clone(),
            access: if *access == tau_config::WebSearchAccess::Live {
                tau_proto::ProviderWebSearchAccess::Live
            } else {
                tau_proto::ProviderWebSearchAccess::Cached
            },
            context_size: *context_size,
        },
    ))
}

fn compile_web_tools_inner(
    policy: &tau_config::WebToolsPolicy,
    model: Option<&tau_proto::ProviderModelInfo>,
    specs: &[tau_proto::ToolSpec],
    enforce_unavailable: bool,
) -> Result<CompiledWebTools, LogicalWebOperation> {
    let allowed_domains = policy.allowed_domains().map(<[String]>::to_vec);
    let domains_available = allowed_domains
        .as_ref()
        .is_none_or(|domains| !domains.is_empty());
    let native_capability = model
        .into_iter()
        .flat_map(|model| &model.hosted_tool_capabilities)
        .map(|capability| {
            let tau_proto::ProviderHostedToolCapability::WebSearch {
                access_modes,
                supports_allowed_domains,
                supports_context_size,
            } = capability;
            (
                access_modes.as_slice(),
                *supports_allowed_domains,
                *supports_context_size,
            )
        })
        .next();
    let mut retained = HashSet::new();
    let mut invocation_policies = HashMap::new();
    let mut hosted = Vec::new();
    let mut external_alias = None;
    let standalone = standalone_candidate(policy, model, specs);

    for (operation, logical) in [
        (LogicalWebOperation::Search, policy.search()),
        (LogicalWebOperation::Fetch, policy.fetch()),
    ] {
        let candidates = logical
            .candidates()
            .map(|(name, candidate)| RankedBacking {
                name,
                priority: candidate.priority(),
                backing: (name, candidate),
            })
            .collect();
        let winner = select_backing(candidates, |(_, candidate)| {
            if !candidate.enabled() || !domains_available {
                return false;
            }
            match candidate {
                tau_config::WebToolCandidate::ModelProvider {
                    access,
                    context_size,
                    ..
                } => {
                    operation == LogicalWebOperation::Search
                        && native_capability.is_some_and(|(access_modes, domains, context)| {
                            let requested_access = if *access == tau_config::WebSearchAccess::Live {
                                tau_proto::ProviderWebSearchAccess::Live
                            } else {
                                tau_proto::ProviderWebSearchAccess::Cached
                            };
                            access_modes.contains(&requested_access)
                                && (allowed_domains.is_none() || domains)
                                && (context_size.is_none() || context)
                        })
                }
                tau_config::WebToolCandidate::Tool { tool, .. }
                    if tool.as_str() == tau_proto::StandaloneSearch::TOOL =>
                {
                    operation == LogicalWebOperation::Search && standalone.is_some()
                }
                tau_config::WebToolCandidate::Tool { tool, .. } => specs.iter().any(|spec| {
                    spec.name == *tool
                        && !is_standalone(spec)
                        && is_managed_logical_web_backing(policy, operation, spec)
                }),
            }
        });
        let mut native = false;
        match winner {
            Some((
                _,
                tau_config::WebToolCandidate::ModelProvider {
                    access,
                    context_size,
                    ..
                },
            )) => {
                native = true;
                hosted.push(tau_proto::HostedToolDefinition::WebSearch {
                    access: if *access == tau_config::WebSearchAccess::Live {
                        tau_proto::ProviderWebSearchAccess::Live
                    } else {
                        tau_proto::ProviderWebSearchAccess::Cached
                    },
                    context_size: *context_size,
                    allowed_domains: allowed_domains.clone().unwrap_or_default(),
                });
            }
            Some((_, tau_config::WebToolCandidate::Tool { tool, .. }))
                if tool.as_str() == tau_proto::StandaloneSearch::TOOL =>
            {
                let (name, binding) = standalone.clone().expect("selected standalone");
                native = true;
                retained.insert(name.clone());
                invocation_policies.insert(
                    name,
                    tau_proto::ToolInvocationPolicy {
                        allowed_web_domains: allowed_domains.clone(),
                        standalone_search: Some(Box::new(binding)),
                        ..Default::default()
                    },
                );
            }
            Some((_, tau_config::WebToolCandidate::Tool { tool, .. })) => {
                retained.insert(tool.clone());
                if allowed_domains.is_some() {
                    invocation_policies.insert(
                        tool.clone(),
                        tau_proto::ToolInvocationPolicy {
                            allowed_web_domains: allowed_domains.clone(),
                            ..Default::default()
                        },
                    );
                }
            }
            None if enforce_unavailable
                && logical.unavailable() == tau_config::WebToolUnavailablePolicy::Error =>
            {
                return Err(operation);
            }
            None => {}
        }
        if native && let Some(tool) = external_search(policy, specs) {
            external_alias = Some(tool.clone());
            retained.insert(tool.clone());
            invocation_policies.insert(
                tool.clone(),
                tau_proto::ToolInvocationPolicy {
                    allowed_web_domains: allowed_domains.clone(),
                    ..Default::default()
                },
            );
        }
    }
    Ok(CompiledWebTools {
        external_alias,
        hosted_tools: hosted,
        retained_tools: retained,
        invocation_policies,
    })
}

impl Harness {
    /// Acquire one actually sorted provider snapshot and account its work in
    /// deterministic regression tests.
    fn sorted_prompt_tool_providers(&self) -> Vec<&tau_core::ToolProvider> {
        #[cfg(test)]
        DISPATCH_PROVIDER_SORT_COUNT.set(DISPATCH_PROVIDER_SORT_COUNT.get() + 1);
        self.tool_routing.registry.all_tool_providers()
    }

    /// Activates already-committed input for the first user agent in the
    /// requested session.
    ///
    /// Tests establish the intended semantic prompt fact before calling this
    /// helper. It drives the production publish-idle activation boundary
    /// without appending another transcript entry.
    #[cfg(test)]
    pub(super) fn send_prompt_to_agent(&mut self, session_id: &str) -> AgentPromptId {
        let cid = self
            .agent_runtime
            .agent_registry
            .agents
            .iter()
            .find(|(_, conv)| {
                conv.identity.session_id.as_str() == session_id
                    && conv.identity.originator.is_user()
            })
            .map(|(cid, _)| cid.clone())
            .expect("test requires an existing user agent");
        self.dispatch_activation_after_publish_idle(&cid);
        self.agent_runtime
            .agent_registry
            .agents
            .get(&cid)
            .and_then(|agent| agent.dispatch.in_flight_prompt.clone())
            .expect("test prompt requires a selected model and durable dispatch owner")
    }

    /// Persist the sole ordinary outer-turn start once its durable inference
    /// checkpoint supplies both the initiating occurrence and unique prompt id.
    pub(super) fn ensure_outer_turn_started(&mut self, cid: &AgentId) {
        let activation = self.outer_turn_activation(cid);
        let restored_turn = activation.as_ref().and_then(|(_, prompt_id)| {
            let turn_id = tau_proto::AgentOuterTurnId::for_prompt(prompt_id);
            let agent = self.agent_runtime.agent_registry.agents.get(cid)?;
            self.session_runtime
                .agent_store
                .agent(agent.identity.agent_id.as_deref()?)
                .is_some_and(|tree| tree.outer_turn_is_open(&turn_id))
                .then_some(turn_id)
        });
        if let Some(turn_id) = restored_turn {
            if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
                agent.turn.outer_turn = path_crate_agent::OuterTurnRuntimeState::Active(turn_id);
                agent.turn.terminal_status_was_available = false;
                agent.turn.finished_normally = false;
                agent.turn.terminal_notice_eligible = false;
                agent.turn.terminal_outer_turn_id = None;
                agent.turn.terminal_context_size_alerts.clear();
            }
            return;
        }
        let runtime_id = self
            .agent_runtime
            .agent_registry
            .accounting_runtime_id
            .clone();
        let start = self
            .agent_runtime
            .agent_registry
            .agents
            .get_mut(cid)
            .and_then(|agent| {
                let (activation, prompt_id) = activation?;
                if !matches!(
                    agent.turn.outer_turn,
                    path_crate_agent::OuterTurnRuntimeState::None
                ) {
                    return None;
                }
                let durable_agent_id = agent.identity.agent_id.clone()?;
                let outer_turn_id = tau_proto::AgentOuterTurnId::for_prompt(&prompt_id);
                agent.turn.prompt_watch_deliveries = Some(path_crate_agent::PromptWatchTurn {
                    id: outer_turn_id.clone(),
                    resumed: false,
                    offered: Default::default(),
                });
                agent.turn.outer_turn =
                    path_crate_agent::OuterTurnRuntimeState::Active(outer_turn_id.clone());
                agent.turn.work_status.reset_working_reminder_rounds();
                agent.turn.terminal_status_was_available = false;
                agent.turn.finished_normally = false;
                agent.turn.terminal_notice_eligible = false;
                agent.turn.terminal_outer_turn_id = None;
                agent.turn.terminal_context_size_alerts.clear();
                Some(tau_proto::AgentOuterTurnStarted {
                    agent_id: durable_agent_id,
                    session_id: agent.identity.session_id.clone(),
                    outer_turn_id,
                    agent_prompt_id: prompt_id,
                    runtime_id,
                    activation,
                })
            });
        if let Some(start) = start {
            self.publish_for_agent(cid, Event::AgentOuterTurnStarted(start));
        }
    }

    /// Resolve the first durable transcript occurrence after an inference
    /// checkpoint's activation cut.
    pub(super) fn outer_turn_activation(
        &self,
        cid: &AgentId,
    ) -> Option<(tau_proto::AgentOuterTurnActivation, AgentPromptId)> {
        let agent = self.agent_runtime.agent_registry.agents.get(cid)?;
        let (through, cut, prompt_id) = match &agent.dispatch.activation_dispatch {
            path_crate_agent::ActivationDispatchState::AwaitingCheckpoint {
                agent_prompt_id,
                through,
                dispatch,
                ..
            }
            | path_crate_agent::ActivationDispatchState::DispatchUncertain {
                agent_prompt_id,
                through,
                dispatch,
                ..
            } if dispatch.operation == tau_proto::PromptOperation::Inference => {
                (*through, dispatch.activation_cut, agent_prompt_id.clone())
            }
            _ => return None,
        };
        let tree = self
            .session_runtime
            .agent_store
            .agent(agent.identity.agent_id.as_deref()?)?;
        let path = tree.branch_node_ids_from(match through {
            tau_proto::AgentHead::Root => None,
            tau_proto::AgentHead::Node(node) => Some(node),
        });
        let occurrence = match cut {
            tau_proto::AgentHead::Root => path.first().copied(),
            tau_proto::AgentHead::Node(cut) => path
                .iter()
                .position(|candidate| *candidate == cut)
                .and_then(|index| path.get(index.saturating_add(1)).copied()),
        };
        let activation = tau_proto::AgentOuterTurnActivation::Journal {
            occurrence: tau_proto::AgentHead::Node(occurrence?),
        };
        Some((activation, prompt_id))
    }

    /// Convert a notification-only running generation into an observable mixed
    /// turn by emitting its delayed start before any eventual stop.
    pub(super) fn promote_lifecycle_notification_turn(&mut self, cid: &AgentId) {
        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
            if !agent.turn.lifecycle_notification_only_turn
                || agent.turn.published_runtime_state != tau_proto::AgentRuntimeState::Running
            {
                return;
            }
            agent.turn.lifecycle_notification_only_turn = false;
        }
    }

    /// Mints a new `AgentPromptId`, registers it with `cid`'s conversation, and
    /// binds the full transient provider request to the durable compact
    /// `AgentPromptStarted` fact's post-commit continuation.
    ///
    /// Linear-prefix invariant: each subsequent prompt for the same
    /// agent branch must be a strict byte-prefix extension of the prior
    /// one. Provider prompt caches (OpenAI, Anthropic, etc.) key
    /// entirely off the prefix bytes, so any per-turn churn in
    /// `system_prompt`, `tools`, or earlier messages busts the cache.
    /// See `linear_agent_prompts_strictly_extend_previous_messages`.
    pub(crate) fn send_prompt_to_agent_for(&mut self, cid: &AgentId) -> Option<AgentPromptId> {
        self.send_prompt_to_agent_for_with_timing(cid, None)
    }

    /// Materialize one inference using timing started by the exact durable
    /// checkpoint callback.
    pub(super) fn send_prompt_to_agent_for_with_timing(
        &mut self,
        cid: &AgentId,
        timing: Option<PromptMaterializationTiming>,
    ) -> Option<AgentPromptId> {
        if self.agent_shutdown_requested() || self.agent_has_open_foreground_tool_round(cid) {
            return None;
        }
        let (
            owned_prompt_id,
            owned_model,
            owned_operation,
            runtime_incarnation,
            agent_id,
            originator,
        ) = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| {
                let (prompt_id, model, operation) = match &agent.dispatch.activation_dispatch {
                    path_crate_agent::ActivationDispatchState::Running {
                        active_attempt_id: compact_prompt_id,
                        model,
                        ..
                    } => (
                        compact_prompt_id.clone(),
                        model.clone(),
                        tau_proto::PromptOperation::StandaloneCompaction,
                    ),
                    path_crate_agent::ActivationDispatchState::DispatchUncertain {
                        agent_prompt_id,
                        dispatch,
                        ..
                    } => (
                        agent_prompt_id.clone(),
                        dispatch.model.clone(),
                        dispatch.operation,
                    ),
                    _ => return None,
                };
                Some((
                    prompt_id,
                    model,
                    operation,
                    agent.identity.runtime_incarnation,
                    agent.identity.agent_id.clone()?,
                    agent.identity.originator.clone(),
                ))
            })?;
        if self.dormant_repair_owns_prompt(cid, &owned_prompt_id) {
            return None;
        }
        if owned_operation == tau_proto::PromptOperation::Inference
            && self
                .inference_compaction_failure(cid, Some(&owned_model))
                .is_some()
        {
            return None;
        }
        if self
            .prompt_coordination
            .prompt_runtime
            .pending_dispatches
            .contains(&owned_prompt_id)
        {
            return None;
        }
        if self.turn_is_paced(cid)
            || !self.agent_context_ready_for(cid)
            || self
                .agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .is_some_and(|agent| agent.dispatch.discovery_fold_pending)
        {
            self.prompt_coordination
                .context_discovery
                .parked_materializations
                .entry(agent_id.clone())
                .or_insert(super::prompt_discovery_render::DiscoveryCheckpointResume {
                    cid: cid.clone(),
                    prompt_id: owned_prompt_id,
                    runtime_incarnation,
                    timing,
                });
            return None;
        }
        if !self
            .provider_runtime
            .model_routes
            .contains_key(&owned_model)
        {
            self.terminalize_undelivered_owned_dispatch(
                cid,
                format!("checkpointed model `{owned_model}` is unavailable"),
                None,
            );
            return None;
        }
        if !self.prepare_checkpointed_attempt(cid, &owned_model, &owned_prompt_id, owned_operation)
        {
            return None;
        }
        let admission = tau_proto::AgentPromptStarted {
            compaction_recall_blob: None,
            agent_prompt_id: owned_prompt_id.clone(),
            agent_id: agent_id.clone(),
            session_id: self.session_runtime.current_session_id.clone(),
            model: owned_model,
            model_params: Some(tau_proto::ModelParams::default()),
            outer_turn_id: None,
            operation: owned_operation,
            originator,
            ctx_id: None,
        };
        let Some(tree) = self.session_runtime.agent_store.agent(agent_id.as_str()) else {
            self.terminalize_owned_dispatch_error(
                cid,
                "prompt materialization lacks one unmaterialized durable owner".to_owned(),
            );
            return None;
        };
        if tree.prompt_started(&owned_prompt_id).is_some() {
            return None;
        }
        if !tree.prompt_started_can_materialize(&admission) {
            self.terminalize_owned_dispatch_error(
                cid,
                "prompt materialization lacks one unmaterialized durable owner".to_owned(),
            );
            return None;
        }
        if !self.prepare_compaction_recall(cid, timing.clone()) {
            return None;
        }
        let (prompt, discovery_render, replay) =
            self.prepare_agent_prompt_for_dispatch_timed(cid, timing.as_ref())?;
        self.ensure_outer_turn_started(cid);
        if prompt.operation == tau_proto::PromptOperation::Inference
            && self
                .agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .is_none_or(|agent| agent.turn.outer_turn.active_id().is_none())
        {
            self.terminalize_owned_dispatch_error(
                cid,
                "ordinary inference lacks durable outer-turn correlation".to_owned(),
            );
            return None;
        }
        let agent_prompt_id = prompt.agent_prompt_id.clone();
        if agent_prompt_id != owned_prompt_id
            || !self
                .prompt_coordination
                .prompt_runtime
                .pending_dispatches
                .insert(agent_prompt_id.clone())
        {
            self.terminalize_owned_dispatch_error(
                cid,
                "prompt materialization did not retain its unique durable owner".to_owned(),
            );
            return None;
        }
        let mut started = tau_proto::AgentPromptStarted::from(&prompt);
        if started.operation == tau_proto::PromptOperation::Inference {
            started.compaction_recall_blob =
                self.compaction_recall_blob(cid, &started.agent_prompt_id);
            started.outer_turn_id = self
                .agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .and_then(|agent| agent.turn.outer_turn.active_id().cloned());
        }
        let provider_connection_id = self
            .provider_runtime
            .model_routes
            .get(&prompt.model)
            .cloned()
            .expect("owned model route was validated before materialization");
        self.enqueue_publish(
            None,
            Event::AgentPromptStarted(started.clone()),
            false,
            true,
            Some(ConversationHeadSync {
                tool_prompt: None,
                user_response_baseline: None,
                cid: cid.clone(),
                agent_id: Some(agent_id),
                session_generation: self.session_runtime.current_session_generation,
                fold_parent: None,
                suppress_activation_dispatch: true,
                continuation: Some(PostCommitContinuation::PromptMaterialization(
                    PromptDispatchContinuation {
                        authority: interception::PromptDispatchAuthority {
                            replay,
                            discovery_render,
                            started,
                            provider_connection_id,
                            runtime_incarnation,
                            materialization_timing: timing,
                        },
                        prompt: path_std_sync::Arc::new(prompt),
                    },
                )),
                notify_watchers: false,
            }),
        );
        Some(agent_prompt_id)
    }

    /// Commit prompt-start authority before one owned output-length successor
    /// fails locally without provider delivery.
    pub(super) fn terminalize_output_length_before_prompt_start(
        &mut self,
        cid: &AgentId,
        message: String,
    ) -> bool {
        let Some((agent_id, originator, continuation)) = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| {
                let path_crate_agent::OutputLengthContinuationState::Active(continuation) =
                    &agent.turn.output_length_continuation
                else {
                    return None;
                };
                Some((
                    agent.identity.agent_id.clone()?,
                    agent.identity.originator.clone(),
                    continuation.clone(),
                ))
            })
        else {
            return false;
        };
        if self.dormant_repair_owns_prompt(cid, &continuation.plan.agent_prompt_id) {
            return true;
        }
        let model_params = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .map(|agent| self.params_for_agent_model(agent, &continuation.plan.dispatch.model))
            .unwrap_or_default();
        let started = tau_proto::AgentPromptStarted {
            compaction_recall_blob: None,
            agent_prompt_id: continuation.plan.agent_prompt_id.clone(),
            agent_id: agent_id.clone(),
            session_id: self.session_runtime.current_session_id.clone(),
            model: continuation.plan.dispatch.model.clone(),
            model_params: Some(model_params),
            outer_turn_id: Some(continuation.plan.owner.outer_turn_id.clone()),
            operation: continuation.plan.dispatch.operation,
            originator: originator.clone(),
            ctx_id: None,
        };
        let response = ProviderResponseFinished {
            dispatch_to_first_semantic_us: None,
            compaction_input_bytes: None,
            error_category: None,
            automatic_compaction_decision: None,
            agent_prompt_id: continuation.plan.agent_prompt_id.clone(),
            agent_id: agent_id.clone(),
            output_items: Vec::new(),
            stop_reason: ProviderStopReason::Error,
            error: Some(message),
            failure_kind: Some(tau_proto::ProviderFailureKind::Unknown),
            context_limit_telemetry: None,
            interrupted_retry: false,
            accepted_trailer_text: Vec::new(),
            full_tool_call_displays: Vec::new(),
            streamed_tool_items: Vec::new(),
            final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
            recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
            output_length_disposition: tau_proto::OutputLengthDisposition::ContinuationTerminal {
                outer_turn_id: continuation.plan.owner.outer_turn_id.clone(),
                source_agent_prompt_id: continuation.plan.owner.source_agent_prompt_id.clone(),
                ordinal: continuation.plan.owner.ordinal,
                outcome: tau_proto::OutputLengthContinuationOutcome::Failed,
                outer_turn_finish_owed: true,
            },
            originator,
            usage: None,
            estimated_api_cost_rates: None,
            estimated_api_cost_increment: None,
            compaction_original_input_tokens: None,
            compaction_output_tokens: None,
            backend: None,
            provider_attempt: Default::default(),
            provider_response_id: None,
            ws_pool_delta: None,
        };
        let prompt_start_committed = self
            .session_runtime
            .agent_store
            .agent(agent_id.as_str())
            .is_some_and(|tree| {
                tree.prompt_started(&continuation.plan.agent_prompt_id)
                    .is_some()
            });
        self.prompt_coordination
            .prompt_runtime
            .local_route_failures
            .insert(response.agent_prompt_id.clone());
        if prompt_start_committed {
            if self
                .agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .is_some_and(|agent| agent.dispatch.pending_cancel.is_some())
            {
                self.prompt_coordination
                    .prompt_runtime
                    .local_route_failures
                    .remove(&response.agent_prompt_id);
                self.finalize_canceled_in_flight_prompt(cid);
            } else {
                let completion = Some(AgentPublishCompletion::OutputLengthContinuation {
                    cancellation: None,
                    batch_parent: self
                        .selected_head_for_agent(cid)
                        .unwrap_or(tau_proto::AgentHead::Root),
                    reducer: CommittedOutputLengthContinuation {
                        response: Box::new(response.clone()),
                        assistant_text: None,
                    },
                });
                self.publish_finished_response_for_agent(cid, None, &response, completion, false);
            }
            return true;
        }
        let batch_parent = self
            .selected_head_for_agent(cid)
            .unwrap_or(tau_proto::AgentHead::Root);
        self.enqueue_publish(
            None,
            Event::AgentPromptStarted(started),
            false,
            true,
            Some(ConversationHeadSync {
                tool_prompt: None,
                user_response_baseline: None,
                cid: cid.clone(),
                agent_id: Some(agent_id),
                session_generation: self.session_runtime.current_session_generation,
                fold_parent: None,
                suppress_activation_dispatch: true,
                continuation: Some(PostCommitContinuation::AgentPublish(Box::new(
                    AgentPublishCompletion::OutputLengthPreDeliveryFailure {
                        batch_parent,
                        response: Box::new(response),
                    },
                ))),
                notify_watchers: false,
            }),
        );
        true
    }

    /// Terminalizes an owned request that never reached a provider, preserving
    /// the existing local route-failure accounting and continuation semantics.
    pub(super) fn terminalize_undelivered_owned_dispatch(
        &mut self,
        cid: &AgentId,
        message: String,
        prepared_response: Option<ProviderResponseFinished>,
    ) {
        if self.terminalize_output_length_before_prompt_start(cid, message.clone()) {
            return;
        }
        let Some(agent) = self.agent_runtime.agent_registry.agents.get(cid) else {
            return;
        };
        let agent_id = agent.identity.agent_id.clone();
        let originator = agent.identity.originator.clone();
        let output_length_owner = match &agent.turn.output_length_continuation {
            path_crate_agent::OutputLengthContinuationState::Active(continuation) => Some((
                continuation.plan.agent_prompt_id.clone(),
                continuation.plan.owner.clone(),
            )),
            _ => None,
        };
        let failure = match &agent.dispatch.activation_dispatch {
            path_crate_agent::ActivationDispatchState::Running {
                id,
                cut,
                resume_through,
                ..
            } => agent_id.map(|agent_id| {
                Event::AgentStandaloneCompactionFailed(tau_proto::AgentStandaloneCompactionFailed {
                    agent_id,
                    transaction_id: id.clone(),
                    cut: *cut,
                    reason: tau_proto::StandaloneCompactionFailureReason::RouteFailed,
                    resume_through: *resume_through,
                    context_retreat: None,
                    output_length_continuation: None,
                    error_category: None,
                    incomplete_response: None,
                })
            }),
            path_crate_agent::ActivationDispatchState::DispatchUncertain {
                agent_prompt_id,
                ..
            } => agent_id.map(|agent_id| {
                let output_length_disposition = output_length_owner
                    .as_ref()
                    .filter(|(prompt_id, _)| prompt_id == agent_prompt_id)
                    .map_or(tau_proto::OutputLengthDisposition::None, |(_, owner)| {
                        tau_proto::OutputLengthDisposition::ContinuationTerminal {
                            outer_turn_id: owner.outer_turn_id.clone(),
                            source_agent_prompt_id: owner.source_agent_prompt_id.clone(),
                            ordinal: owner.ordinal,
                            outcome: tau_proto::OutputLengthContinuationOutcome::Failed,
                            outer_turn_finish_owed: true,
                        }
                    });
                let mut response = prepared_response.unwrap_or_else(|| {
                    undelivered_response(
                        agent_prompt_id.clone(),
                        agent_id,
                        originator,
                        message,
                        tau_proto::ProviderFailureKind::Unknown,
                    )
                });
                response.output_length_disposition = output_length_disposition;
                Event::ProviderResponseFinished(response)
            }),
            _ => None,
        };
        if let Some(Event::ProviderResponseFinished(response)) = failure.as_ref() {
            self.prompt_coordination
                .prompt_runtime
                .local_route_failures
                .insert(response.agent_prompt_id.clone());
            self.invalidate_working_status_after_unsuccessful_terminal(cid);
        }
        if let Some(Event::ProviderResponseFinished(response)) = failure.as_ref()
            && matches!(
                response.output_length_disposition,
                tau_proto::OutputLengthDisposition::ContinuationTerminal { .. }
            )
        {
            let completion = Some(AgentPublishCompletion::OutputLengthContinuation {
                cancellation: None,
                batch_parent: self
                    .selected_head_for_agent(cid)
                    .unwrap_or(tau_proto::AgentHead::Root),
                reducer: CommittedOutputLengthContinuation {
                    response: Box::new(response.clone()),
                    assistant_text: None,
                },
            });
            self.publish_finished_response_for_agent(cid, None, response, completion, false);
            return;
        }
        if let Some(failure) = failure {
            let agent_prompt_id = match &failure {
                Event::ProviderResponseFinished(response) => response.agent_prompt_id.clone(),
                _ => {
                    self.publish_for_agent(cid, failure);
                    return;
                }
            };
            self.publish_event_for_agent_with_completion(
                cid,
                None,
                failure,
                Some(AgentPublishCompletion::LocalDispatchFailure {
                    agent_prompt_id,
                    abandoned_retry: false,
                }),
                false,
            );
        }
    }

    /// Durably close owned dispatch work that became invalid after its
    /// pre-check but before the intercepted dispatch checkpoint committed.
    pub(super) fn terminalize_owned_dispatch_error(&mut self, cid: &AgentId, message: String) {
        if self.terminalize_output_length_before_prompt_start(cid, message.clone()) {
            return;
        }
        let Some(agent) = self.agent_runtime.agent_registry.agents.get(cid) else {
            return;
        };
        let Some(agent_id) = agent.identity.agent_id.clone() else {
            return;
        };
        let originator = agent.identity.originator.clone();
        let failure = match &agent.dispatch.activation_dispatch {
            path_crate_agent::ActivationDispatchState::Running {
                id,
                cut,
                resume_through,
                ..
            } => {
                Event::AgentStandaloneCompactionFailed(tau_proto::AgentStandaloneCompactionFailed {
                    agent_id,
                    transaction_id: id.clone(),
                    cut: *cut,
                    reason: tau_proto::StandaloneCompactionFailureReason::RouteFailed,
                    resume_through: *resume_through,
                    context_retreat: None,
                    output_length_continuation: None,
                    error_category: None,
                    incomplete_response: None,
                })
            }
            path_crate_agent::ActivationDispatchState::DispatchUncertain {
                agent_prompt_id,
                ..
            } => {
                let agent_prompt_id = agent_prompt_id.clone();
                self.prompt_coordination
                    .prompt_runtime
                    .local_route_failures
                    .insert(agent_prompt_id.clone());
                Event::ProviderResponseFinished(ProviderResponseFinished {
                    dispatch_to_first_semantic_us: None,
                    compaction_input_bytes: None,
                    error_category: None,
                    automatic_compaction_decision: None,
                    estimated_api_cost_rates: None,
                    estimated_api_cost_increment: None,

                    agent_prompt_id,
                    agent_id,
                    output_items: Vec::new(),
                    stop_reason: ProviderStopReason::Error,
                    error: Some(message),
                    failure_kind: Some(tau_proto::ProviderFailureKind::Unknown),
                    context_limit_telemetry: None,
                    interrupted_retry: false,
                    accepted_trailer_text: Vec::new(),
                    full_tool_call_displays: Vec::new(),
                    streamed_tool_items: Vec::new(),
                    final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
                    recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
                    output_length_disposition: tau_proto::OutputLengthDisposition::None,
                    originator,
                    usage: None,
                    compaction_original_input_tokens: None,
                    compaction_output_tokens: None,
                    backend: None,
                    provider_attempt: Default::default(),
                    provider_response_id: None,
                    ws_pool_delta: None,
                })
            }
            _ => return,
        };
        if matches!(failure, Event::ProviderResponseFinished(_)) {
            self.invalidate_working_status_after_unsuccessful_terminal(cid);
        }
        self.publish_for_agent(cid, failure);
    }

    /// Invalidate a Working report when a synthetic unsuccessful terminal
    /// bypasses the ordinary provider-response gate.
    pub(super) fn invalidate_working_status_after_unsuccessful_terminal(&mut self, cid: &AgentId) {
        let changed = self
            .agent_runtime
            .agent_registry
            .agents
            .get_mut(cid)
            .is_some_and(|agent| agent.turn.work_status.invalidate_working());
        if changed {
            self.notify_work_status_transition(cid);
        }
    }

    /// Builds one prompt request and records the live in-flight bookkeeping
    /// needed to route the corresponding provider response. The prompt payload
    /// is returned to the caller and retained only by the compact prompt fact's
    /// live continuation; semantic persistence never stores it.
    pub(super) fn prepare_agent_prompt_for_dispatch(
        &mut self,
        cid: &AgentId,
    ) -> Option<AgentPromptCreated> {
        self.prepare_agent_prompt_for_dispatch_timed(cid, None)
            .map(|(prompt, ..)| prompt)
    }

    /// Builds a provider prompt while optionally recording content-free local
    /// materialization diagnostics.
    fn prepare_agent_prompt_for_dispatch_timed(
        &mut self,
        cid: &AgentId,
        timing: Option<&PromptMaterializationTiming>,
    ) -> Option<(
        AgentPromptCreated,
        super::prompt_discovery_render::PromptDiscoveryRender,
        crate::prompt::ProviderReplay,
    )> {
        let _ = self.ensure_agent_id_for_agent(cid);
        let conv = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .expect("prepare_agent_prompt_for_dispatch: unknown agent id");
        let originator = conv.identity.originator.clone();
        let role_name = self.role_name_for_agent(conv);
        let (prompt_model, owned_operation) = match &conv.dispatch.activation_dispatch {
            path_crate_agent::ActivationDispatchState::Running { model, .. } => (
                Some(model.clone()),
                tau_proto::PromptOperation::StandaloneCompaction,
            ),
            path_crate_agent::ActivationDispatchState::DispatchUncertain { dispatch, .. } => {
                (Some(dispatch.model.clone()), dispatch.operation)
            }
            _ => (
                self.model_for_agent_role(conv),
                tau_proto::PromptOperation::Inference,
            ),
        };
        let prompt_params = prompt_model
            .as_ref()
            .map(|model| self.params_for_agent_model(conv, model))
            .unwrap_or_default();
        let Some(model) = prompt_model else {
            self.emit_info(&format!(
                "role `{role_name}` has no available model — use :role to pick a role, :model <provider>/<model> to pick an agent model, or enable a provider"
            ));
            return None;
        };
        if owned_operation == tau_proto::PromptOperation::Inference
            && conv.identity.model_override.is_none()
            && let path_crate_agent::ActivationDispatchState::DispatchUncertain { .. } =
                &conv.dispatch.activation_dispatch
        {
            // A resumed accepted checkpoint owns its concrete route even if
            // startup quotas would now prefer another account. Keep subsequent
            // turns on that destination for a role alias, but never rewrite
            // an explicit selection made while the checkpoint was pending.
            let requested = self.requested_agent_model(&role_name, None);
            if let Some(requested) = requested
                && requested.model == model.model
                && self
                    .config
                    .accepted_harness_settings
                    .provider_aliases
                    .contains(&requested.provider)
            {
                *conv.identity.context_model.borrow_mut() =
                    Some(crate::agent::ContextModelSelection {
                        requested: requested.clone(),
                        resolved: model.clone(),
                    });
            }
        }
        if let Some(role) = self.config.available_roles.get(&role_name)
            && let Some(message) = compaction_reserve_configuration_error(
                &role_name,
                role,
                &model,
                self.provider_runtime.model_info.get(&model),
            )
        {
            self.emit_harness_failure(&message);
            self.terminalize_owned_dispatch_error(cid, message);
            return None;
        }
        // Non-tool extension side agents (`std-notifications`' idle summary,
        // etc.) must not execute tools. Provider `tool_choice: none` is the
        // upstream authority; local rejection alone cannot contain hosted
        // tools.
        let is_non_tool_ext_query = Self::agent_uses_non_tool_prompt_surface(conv);
        let tool_choice = if is_non_tool_ext_query {
            tau_proto::ToolChoice::None
        } else {
            tau_proto::ToolChoice::Auto
        };
        // Walk the agent's *own* branch, not whatever tree.head
        // currently points at. With multiple side agents
        // running concurrently their tree mutations interleave, so
        // tree.head is an unreliable signal for "where this
        // conversation lives". Reading from `conv.head` keeps the
        // assembled prompt scoped to this agent's history and
        // prevents orphan ToolUse blocks from cross-branch state.
        let compaction_transaction = match &conv.dispatch.activation_dispatch {
            path_crate_agent::ActivationDispatchState::Running {
                id,
                cut,
                resume_through,
                ..
            } => Some((id.clone(), *cut, *resume_through)),
            _ => None,
        };
        let checkpointed_inference = match &conv.dispatch.activation_dispatch {
            path_crate_agent::ActivationDispatchState::DispatchUncertain {
                owner,
                agent_prompt_id,
                through,
                dispatch,
            } => {
                tracing::trace!(
                    target: "tau_harness",
                    transaction_id = ?owner.transaction_id(),
                    agent_prompt_id = %agent_prompt_id,
                    activation_cut = ?Some(dispatch.activation_cut),
                    "materializing checkpointed inference"
                );
                Some((agent_prompt_id.clone(), *through))
            }
            _ => None,
        };
        let reserved_compact_prompt_id = match &conv.dispatch.activation_dispatch {
            path_crate_agent::ActivationDispatchState::Running {
                active_attempt_id: prompt_id,
                ..
            } => Some(prompt_id.clone()),
            _ => None,
        };
        let head = conv.selected_prompt_context_head();
        let standalone_window = match &conv.dispatch.activation_dispatch {
            path_crate_agent::ActivationDispatchState::Running { id, cut, .. } => conv
                .identity
                .agent_id
                .as_deref()
                .and_then(|agent_id| self.session_runtime.agent_store.agent(agent_id))
                .and_then(|tree| tree.standalone_compaction_active_head(id))
                .map(|active_head| (active_head, *cut)),
            _ => None,
        };

        let agent_id_for_tree = conv.identity.agent_id.clone();
        let tree = agent_id_for_tree
            .as_deref()
            .and_then(|agent_id| self.session_runtime.agent_store.agent(agent_id));
        if let Some(message) = self.shell_tool_style_error(Some(&model)) {
            self.emit_harness_failure(&message);
            self.terminalize_owned_dispatch_error(cid, message);
            return None;
        }
        let stage_started = stage_start(timing);
        let (prompt_context, replay) = match tree {
            Some(tree) => {
                let (head, cut) = standalone_window.map_or((head, None), |(through, cut)| {
                    (through.as_option(), Some(cut))
                });
                match crate::prompt::assemble_prompt_context_for_provider(
                    tree,
                    head,
                    cut,
                    &model.provider,
                    &self.compatible_provider_replay_sources(&model),
                ) {
                    Ok(projected) => projected,
                    Err(message) => {
                        self.emit_harness_failure(message);
                        self.terminalize_owned_dispatch_error(cid, message.to_owned());
                        return None;
                    }
                }
            }
            None => (
                crate::prompt::AssembledPromptContext {
                    context: tau_proto::PromptContext::default(),
                    contains_payload_envelope_provenance_projection: false,
                },
                Default::default(),
            ),
        };
        let recall_notice = self.compaction_recall_notice(
            cid,
            standalone_window.map_or(head, |(through, _)| through.as_option()),
            standalone_window.map(|(_, cut)| cut),
        );
        let contains_payload_envelope_provenance_projection = prompt_context
            .contains_payload_envelope_provenance_projection
            || recall_notice.is_some();
        let history_provenance = contains_payload_envelope_provenance_projection;
        let mut context = prompt_context.context;
        self.project_exec_history(&model, &mut context);
        if let Some((notice, time)) = recall_notice {
            // A separate harness-owned part preserves native/local replacement
            // bytes and does not let archived text manufacture provenance.
            context.blocks.insert(
                usize::from(!context.blocks.is_empty()),
                tau_proto::ContextBlock::UserInput(tau_proto::UserInputBlock {
                    items: vec![ContextItem::Message(tau_proto::MessageItem {
                        provider_content: Vec::new(),
                        role: tau_proto::ContextRole::System,
                        content: vec![tau_proto::ContentPart::Text {
                            text: tau_proto::SemanticEnvelope::CompactionRecall
                                .render_at(time, &notice),
                        }],
                        phase: None,
                        responses_raw_json: None,
                    })],
                }),
            );
        }
        let live_inline = matches!(
            (&conv.dispatch.inline_compaction, &checkpointed_inference, tree, head),
            (Some(inline), Some((prompt, _)), Some(tree), Some(head))
                if inline.attempt.as_ref() == Some(prompt)
                    && inline.model == model
                    && self.provider_runtime.model_info.get(&model).is_some_and(|info| info.supports_compaction)
                    && tree.active_provider_window_contains(
                        tau_proto::AgentHead::Node(head),
                        tau_proto::AgentHead::Node(inline.node),
                    )
        );
        if let Some(timing) = timing {
            timing.record(
                MaterializationStage::BranchContext,
                stage_started
                    .expect("enabled timing has a stage start")
                    .elapsed(),
            );
        }
        let operation = owned_operation;
        let durable_agent_id = agent_id_for_tree.clone();
        let route = (
            role_name.clone(),
            model.clone(),
            self.codemode_selection(Some(&model)),
        );
        let through = standalone_window.map_or_else(
            || head.map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node),
            |(_, cut)| cut,
        );
        // A schema-guided activation must see the actual tool surface:
        // pinning a formerly nonempty set would suppress its decoding hint,
        // and pinning an empty one could allow the hint alongside new tools.
        let schema_requested = conv
            .dispatch
            .next_prompt
            .as_ref()
            .is_some_and(|next| next.response_schema.is_some());
        let previous = conv.dispatch.catalog.as_ref().filter(|window| {
            !schema_requested
                && window.route == route
                && tree
                    .is_some_and(|tree| tree.active_provider_window_contains(through, window.head))
        });

        let surface = match self.prepare_prompt_surface_for_dispatch_timed(
            &role_name,
            durable_agent_id.as_ref(),
            durable_agent_id.as_ref(),
            &model,
            is_non_tool_ext_query,
            contains_payload_envelope_provenance_projection,
            previous,
            timing,
        ) {
            Ok(surface) => surface,
            Err(PromptSurfaceError::DuplicateToolName(name)) => {
                let message = format!(
                    "cannot dispatch prompt for role `{role_name}`: effective tool surface contains duplicate model-visible name `{name}`"
                );
                self.emit_harness_failure(&message);
                self.terminalize_owned_dispatch_error(cid, message);
                return None;
            }
            Err(PromptSurfaceError::Render(error)) => {
                let message =
                    format!("failed to render system prompt for role `{role_name}`: {error}");
                self.emit_harness_failure(&message);
                self.terminalize_owned_dispatch_error(cid, message);
                return None;
            }
            Err(
                PromptSurfaceError::WebUnavailable(message)
                | PromptSurfaceError::RequiredToolsUnavailable(message),
            ) => {
                self.emit_harness_failure(&message);
                self.terminalize_owned_dispatch_error(cid, message);
                return None;
            }
        };
        let MaterializedPromptSurface {
            exec_catalog,
            mut discovery_render,
            media_grants,
            route_backings,
            status_enabled,
            attention_enabled,
            tool_specs,
            tool_definitions: mut tools,
            hosted_tools,
            invocation_policies: tool_invocation_policies,
            system_prompt,
            reusable_system_prompt_bytes,
            context_size_alerts,
        } = surface;
        if !is_non_tool_ext_query {
            // Compact requests can use an earlier cut and never advance the
            // live agent's catalog. Ordinary turns update it in place.
            let slot = &mut self
                .agent_runtime
                .agent_registry
                .agents
                .get_mut(cid)
                .expect("known agent")
                .dispatch
                .catalog;
            let mut compact_copy;
            let catalog = if operation.is_inference() {
                slot
            } else {
                compact_copy = slot.clone();
                &mut compact_copy
            };
            let metadata = &mut discovery_render.metadata;
            if let Some(window) = catalog.as_mut().filter(|_| metadata.exec_catalog.is_some()) {
                window.project(through, &mut context, &mut tools, exec_catalog);
            } else {
                let baseline = exec_catalog.baseline();
                metadata.exec_catalog = Some(baseline.clone());
                *catalog = Some(CatalogWindow::new(
                    route,
                    (through, context.blocks.len()),
                    baseline,
                    hosted_tools.clone(),
                    metadata.incremental_tools(),
                    &tools,
                    exec_catalog,
                ));
            }
        }
        if compaction_transaction.is_some() || live_inline {
            context.blocks.push(tau_proto::ContextBlock::UserInput(
                tau_proto::UserInputBlock {
                    items: vec![ContextItem::CompactionTrigger],
                },
            ));
        }
        discovery_render.history_provenance = history_provenance;
        let durable_agent_id = agent_id_for_tree.as_deref().unwrap_or(cid.as_ref());
        let agent_prompt_id = reserved_compact_prompt_id
            .or_else(|| checkpointed_inference.map(|(prompt_id, _)| prompt_id))
            .unwrap_or_else(|| {
                let prompt_index = self
                    .agent_runtime
                    .agent_registry
                    .agents
                    .get_mut(cid)
                    .expect("prepare_agent_prompt_for_dispatch: unknown agent id")
                    .dispatch
                    .next_prompt_index;
                if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
                    agent.dispatch.next_prompt_index += 1;
                }
                AgentPromptId::parse(format!("ap-{durable_agent_id}-{prompt_index}"))
                    .expect("known-safe AgentPromptId must be valid")
            });
        self.prompt_coordination
            .prompt_runtime
            .agents
            .insert(agent_prompt_id.clone(), cid.clone());
        // Standalone work can precede the submitted prompt's first inference.
        // Only that inference binds the UI client to the outer turn.
        let (ctx_id, response_schema) = if operation.is_inference()
            && let Some(next) = self
                .agent_runtime
                .agent_registry
                .agents
                .get_mut(cid)
                .and_then(|agent| agent.dispatch.next_prompt.take())
        {
            // Consume the hint even when this request has tools. It must
            // never transfer to a continuation, side query or later turn.
            let hint = next.response_schema.and_then(|(owner, hint)| {
                // A committed prompt may lose its route or branch before
                // materialization. A slot alone cannot prove this activation.
                (!is_non_tool_ext_query
                    && tools.is_empty()
                    && hosted_tools.is_empty()
                    && !status_enabled
                    && !attention_enabled
                    && matches!(self.outer_turn_activation(cid),
                        Some((tau_proto::AgentOuterTurnActivation::Journal { occurrence }, id))
                        if occurrence == owner && id == agent_prompt_id))
                .then_some(hint)
            });
            (Some(next.ctx_id), hint)
        } else {
            (None, None)
        };
        if let Some(c) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
            c.dispatch.in_flight_prompt = Some(agent_prompt_id.clone());
        }
        self.set_agent_turn_state(
            cid,
            AgentTurnState::AgentThinking {
                agent_prompt_id: agent_prompt_id.clone(),
            },
        );

        let stage_started = stage_start(timing);
        if operation != tau_proto::PromptOperation::StandaloneCompaction {
            self.session_runtime
                .current_session_state
                .token_usage
                .start_request(&model);
        }
        self.prompt_coordination
            .prompt_runtime
            .models
            .insert(agent_prompt_id.clone(), model.clone());
        let context_limit_snapshot = self.prompt_context_limit_snapshot(cid, &model, operation);
        self.prompt_coordination
            .prompt_runtime
            .context_limits
            .insert(agent_prompt_id.clone(), context_limit_snapshot);
        self.prompt_coordination
            .prompt_runtime
            .context_size_alerts
            .insert(agent_prompt_id.clone(), context_size_alerts);
        let compactions = self
            .config
            .available_roles
            .get(&role_name)
            .map(|role| {
                resolve_compaction_policies_for_prompt(
                    &model,
                    self.provider_runtime.model_info.get(&model),
                    &role.compactions,
                )
                .expect("compaction reserves were validated before prompt materialization")
            })
            .unwrap_or_default();
        self.prompt_coordination
            .prompt_runtime
            .compaction_policies
            .insert(agent_prompt_id.clone(), compactions);
        self.prompt_coordination.prompt_runtime.operations.insert(
            agent_prompt_id.clone(),
            (
                operation,
                compaction_transaction
                    .as_ref()
                    .is_some_and(|(_, _, resume)| resume.is_some()),
            ),
        );
        let selection = self.codemode_selection(Some(&model));
        self.prompt_coordination
            .prompt_runtime
            .tool_routing
            .codemode
            .insert(agent_prompt_id.clone(), selection);
        let public_message = tool_specs
            .iter()
            .any(|spec| spec.name.as_str() == "message");
        let direct_messages = route_backings
            .into_iter()
            .filter(|spec| public_message && spec.is_direct_message_backing())
            .filter_map(|spec| self.freeze_direct_message(spec))
            .collect();
        self.prompt_coordination
            .prompt_runtime
            .tool_routing
            .direct_messages
            .insert(agent_prompt_id.clone(), direct_messages);
        let (backing_connections, names) = self.selected_backing_connections(&tool_specs);
        if !names.is_empty() {
            let model_tags = self
                .provider_runtime
                .model_info
                .get(&model)
                .map(|info| info.tags.clone())
                .unwrap_or_default();
            self.prompt_coordination
                .prompt_runtime
                .tool_routing
                .ordinary_scoped
                .insert(
                    agent_prompt_id.clone(),
                    super::prompt_runtime_state::ScopedSelection { names, model_tags },
                );
        }
        if tool_specs
            .iter()
            .any(|spec| spec.name.as_str() == crate::codemode::NAME)
        {
            let automatic = tool_specs
                .iter()
                .filter_map(|spec| {
                    let provider = self
                        .tool_routing
                        .registry
                        .resolve_provider(spec.name.as_str())?;
                    self.exec_eligible(spec, provider, Some(cid))?
                        .pin_connection
                        .then(|| (spec.name.clone(), provider.connection_id.clone()))
                })
                .collect();
            for (media, grant) in media_grants {
                self.prompt_coordination
                    .prompt_runtime
                    .tool_routing
                    .print_grants
                    .insert((agent_prompt_id.clone(), media), grant);
            }
            self.prompt_coordination
                .prompt_runtime
                .tool_routing
                .automatic_exec_connections
                .insert(agent_prompt_id.clone(), automatic);
        }
        if attention_enabled {
            self.prompt_coordination
                .prompt_runtime
                .trailer_prompts
                .attention
                .insert(agent_prompt_id.clone());
        } else {
            self.prompt_coordination
                .prompt_runtime
                .trailer_prompts
                .attention
                .remove(&agent_prompt_id);
        }
        if status_enabled {
            self.prompt_coordination
                .prompt_runtime
                .trailer_prompts
                .status
                .insert(agent_prompt_id.clone());
        } else {
            self.prompt_coordination
                .prompt_runtime
                .trailer_prompts
                .status
                .remove(&agent_prompt_id);
        }
        self.prompt_coordination
            .prompt_runtime
            .tool_routing
            .backing_tool_connections
            .insert(agent_prompt_id.clone(), backing_connections);
        self.prompt_coordination
            .prompt_runtime
            .tool_specs
            .insert(agent_prompt_id.clone(), tool_specs);
        self.prompt_coordination
            .prompt_runtime
            .tool_routing
            .tool_invocation_policies
            .insert(agent_prompt_id.clone(), tool_invocation_policies);
        let session_id = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .expect("agent still exists")
            .identity
            .session_id
            .clone();
        let agent_id = self
            .ensure_agent_id_for_agent(cid)
            .expect("agent has durable id");
        let compaction = self.compaction_context_for_agent(cid, &model);
        if let Some(timing) = timing {
            timing.record(
                MaterializationStage::Accounting,
                stage_started
                    .expect("enabled timing has a stage start")
                    .elapsed(),
            );
            #[cfg(test)]
            note_count_work();
            let context_items = context.flatten_iter().count();
            let images = context
                .flatten_iter()
                .map(|item| item.provider_content().len())
                .fold(0_usize, usize::saturating_add);
            let schema_bytes = tools
                .iter()
                .filter_map(|tool| tool.parameters.as_ref())
                .map(serialized_json_len)
                .fold(0_usize, usize::saturating_add);
            timing.set_counts(MaterializationCounts {
                tools: tools.len(),
                schema_bytes,
                context_blocks: context.blocks.len(),
                context_items,
                images,
                recipients: 0,
            });
        }
        let local_summary_continuation = self
            .session_runtime
            .agent_store
            .agent(agent_id.as_str())
            .map(|tree| tree.local_summary_continuation_steps(&agent_prompt_id))
            .unwrap_or_default();
        let summary_time = self
            .session_runtime
            .agent_store
            .agent(agent_id.as_str())
            .and_then(|tree| tree.summary_request_time(&agent_prompt_id));
        Some((
            AgentPromptCreated {
                response_schema,
                summary_time,
                agent_prompt_id,
                agent_id,
                session_id,
                system_prompt,
                reusable_system_prompt_bytes,
                context,
                tools,
                tools_ref: None,
                local_summary_continuation,
                hosted_tools,
                model,
                model_params: prompt_params,
                tool_choice,
                originator,
                ctx_id,
                compaction,
                operation,
            },
            discovery_render,
            replay,
        ))
    }

    /// Refresh only current discovery content inside one undelivered request.
    pub(super) fn refresh_undelivered_prompt_discovery(
        &mut self,
        prompt: &mut AgentPromptCreated,
        render: &mut super::prompt_discovery_render::PromptDiscoveryRender,
    ) -> Result<(), String> {
        let Some(frozen) = self
            .prompt_coordination
            .context_discovery
            .frozen_agents
            .get(&prompt.agent_id)
        else {
            return Ok(());
        };
        let revision = frozen.revision;
        if render.revision == revision {
            return Ok(());
        }
        let provenance = render.history_provenance;
        let providers = render.providers.iter().collect::<Vec<_>>();
        let rendered = self
            .try_build_system_prompt_for_role_and_agent_with_snapshot(
                &render.role,
                Some(&prompt.agent_id),
                Some(&prompt.agent_id),
                &render.capabilities,
                Some(&prompt.model),
                &render.metadata,
                !prompt.hosted_tools.is_empty(),
                provenance,
                &providers,
                &render.effective_names,
            )
            .map_err(|error| format!("failed to refresh discovery prompt content: {error}"))?;
        prompt.system_prompt = rendered.system_prompt;
        prompt.reusable_system_prompt_bytes = rendered.reusable_system_prompt_bytes;
        self.prompt_coordination
            .prompt_runtime
            .context_size_alerts
            .insert(prompt.agent_prompt_id.clone(), rendered.context_size_alerts);
        render.revision = revision;
        Ok(())
    }

    /// Validate the current prompt surface before committing the durable
    /// inference-dispatch checkpoint.
    pub(crate) fn validate_prompt_render_for_dispatch(&mut self, cid: &AgentId) -> bool {
        let Some(conv) = self.agent_runtime.agent_registry.agents.get(cid) else {
            return false;
        };
        // Durable successors already owe a dispatch on a captured model.
        // Validate them during owned materialization, where an unavailable
        // route or invalid surface can close the checkpoint and release the
        // grant. Rejecting them here would strand a claimed retry.
        if self.captured_inference_model(cid, conv).is_some() {
            return true;
        }
        let role_name = self.role_name_for_agent(conv);
        let model = match &conv.turn.output_length_continuation {
            path_crate_agent::OutputLengthContinuationState::Planned(continuation) => {
                Some(continuation.dispatch.model.clone())
            }
            path_crate_agent::OutputLengthContinuationState::OwnerReady(continuation)
            | path_crate_agent::OutputLengthContinuationState::OwnerPending(continuation)
            | path_crate_agent::OutputLengthContinuationState::Active(continuation) => {
                Some(continuation.plan.dispatch.model.clone())
            }
            path_crate_agent::OutputLengthContinuationState::None
            | path_crate_agent::OutputLengthContinuationState::Spent { .. } => {
                self.model_for_agent_role(conv)
            }
        };
        let Some(model) = model else {
            return true;
        };
        if let Some(role) = self.config.available_roles.get(&role_name)
            && let Some(message) = compaction_reserve_configuration_error(
                &role_name,
                role,
                &model,
                self.provider_runtime.model_info.get(&model),
            )
        {
            self.emit_harness_failure(&message);
            self.fail_initial_prompt_materialization(
                cid,
                "failed to validate compaction reserve configuration",
            );
            return false;
        }
        let is_non_tool_ext_query = Self::agent_uses_non_tool_prompt_surface(conv);
        if let Some(message) = self.shell_tool_style_error(Some(&model)) {
            self.emit_harness_failure(&message);
            self.fail_initial_prompt_materialization(
                cid,
                "failed to validate initial prompt tool surface",
            );
            return false;
        }
        let durable_agent_id = conv.identity.agent_id.clone();
        let contains_payload_envelope_provenance_projection = conv
            .identity
            .agent_id
            .as_deref()
            .and_then(|agent_id| self.session_runtime.agent_store.agent(agent_id))
            .map(|tree| {
                crate::prompt::active_prompt_context_contains_payload_envelope_provenance_projection(
                    tree,
                    conv.selected_prompt_context_head(),
                )
            })
            .unwrap_or(false);
        match self.prepare_prompt_surface_for_dispatch_timed(
            &role_name,
            durable_agent_id.as_ref(),
            durable_agent_id.as_ref(),
            &model,
            is_non_tool_ext_query,
            contains_payload_envelope_provenance_projection,
            None,
            None,
        ) {
            Ok(_) => true,
            Err(error) => {
                let message = match error {
                    PromptSurfaceError::DuplicateToolName(name) => format!(
                        "cannot dispatch prompt for role `{role_name}`: effective tool surface contains duplicate model-visible name `{name}`"
                    ),
                    PromptSurfaceError::Render(error) => format!(
                        "cannot dispatch prompt for role `{role_name}` until its template is repaired: {error}"
                    ),
                    PromptSurfaceError::WebUnavailable(message)
                    | PromptSurfaceError::RequiredToolsUnavailable(message) => message,
                };
                self.emit_harness_failure(&message);
                self.fail_initial_prompt_materialization(
                    cid,
                    "failed to validate initial prompt tool surface",
                );
                false
            }
        }
    }

    pub(crate) fn role_name_for_agent(&self, conv: &Agent) -> String {
        conv.identity
            .role
            .clone()
            .unwrap_or_else(|| self.config.selected_role.clone())
    }

    pub(super) fn role_name_for_agent_id(&self, cid: &AgentId) -> String {
        self.agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|conv| conv.identity.role.clone())
            .unwrap_or_else(|| self.config.selected_role.clone())
    }

    pub(super) fn model_for_agent_role(&self, conv: &Agent) -> Option<ModelId> {
        let role_name = self.role_name_for_agent(conv);
        let requested =
            self.requested_agent_model(&role_name, conv.identity.model_override.as_ref());
        let aliases = &self.config.accepted_harness_settings.provider_aliases;
        if let Some(requested) = requested
            && aliases.contains(&requested.provider)
        {
            let mut selection = conv.identity.context_model.borrow_mut();
            if selection
                .as_ref()
                .is_none_or(|selection| &selection.requested != requested)
            {
                *selection = Some(crate::agent::ContextModelSelection {
                    requested: requested.clone(),
                    resolved: self.resolve_context_model(requested),
                });
            }
            let model = selection
                .as_ref()
                .expect("context selection initialized")
                .resolved
                .clone();
            return self
                .provider_runtime
                .model_routes
                .contains_key(&model)
                .then_some(model);
        }
        // Explicitly switching away from an alias ends its selection, even if
        // an operator later chooses that same alias again.
        conv.identity.context_model.borrow_mut().take();
        if let Some(model) = conv.identity.model_override.clone()
            && self.provider_runtime.model_routes.contains_key(&model)
        {
            return Some(model);
        }
        model_for_role(
            &self.config.accepted_harness_settings.provider_aliases,
            &self.provider_runtime.model_info,
            &self.config.available_roles,
            &role_name,
        )
    }

    /// Selects one concrete route for a new context without mutating quota.
    pub(super) fn resolve_context_model(&self, requested: &ModelId) -> ModelId {
        let provider = self
            .config
            .accepted_harness_settings
            .provider_aliases
            .resolve(&requested.provider, self.alias_scores());
        ModelId::new(provider, requested.model.clone())
    }

    /// Share live quota and startup hint eligibility with non-pinning
    /// discovery.
    pub(super) fn alias_scores(
        &self,
    ) -> impl Fn(&tau_proto::ProviderName) -> Option<Option<u16>> + '_ {
        use std::time::SystemTime;

        use tau_config::provider_usage_hint::ProviderUsageHint;
        let now_ms = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| {
                elapsed.as_millis().try_into().unwrap_or(u64::MAX)
            });
        move |provider| {
            if self
                .provider_runtime
                .quota
                .get(provider)
                .is_some_and(|current| current.startup_hint_eligible)
            {
                return None;
            }
            self.current_provider_quota(provider).map(|quota| {
                ProviderUsageHint::from_windows(provider.clone(), &quota.windows)?.remaining(now_ms)
            })
        }
    }

    /// Preserves alias references while retaining unavailable raw-override
    /// fallback to the role, as ordinary dispatch has always done.
    fn requested_agent_model<'a>(
        &'a self,
        role: &str,
        model_override: Option<&'a ModelId>,
    ) -> Option<&'a ModelId> {
        model_override
            .filter(|model| {
                self.config
                    .accepted_harness_settings
                    .provider_aliases
                    .contains(&model.provider)
                    || self.provider_runtime.model_routes.contains_key(*model)
            })
            .or_else(|| self.config.available_roles.get(role)?.model.as_ref())
    }

    /// Whether preliminary role checks must defer provider-specific admission
    /// until the actual context destination is selected.
    pub(super) fn role_uses_provider_alias(&self, role: &str) -> bool {
        self.config
            .available_roles
            .get(role)
            .and_then(|role| role.model.as_ref())
            .is_some_and(|model| {
                self.config
                    .accepted_harness_settings
                    .provider_aliases
                    .contains(&model.provider)
            })
    }

    /// Selects and validates one concrete destination before identity
    /// publication. Callers carry this result unchanged through creation.
    pub(super) fn prepare_new_agent_context(
        &self,
        role: &str,
        model_override: Option<&ModelId>,
    ) -> Result<crate::agent::PreparedAgentContext, String> {
        let context = self.select_new_agent_context(role, model_override);
        self.validate_prepared_agent_context(role, &context)?;
        Ok(context)
    }

    /// Pins a context's alias choice without requiring an inference route.
    /// Admission must separately validate real agents or provisional previews.
    pub(super) fn select_new_agent_context(
        &self,
        role: &str,
        model_override: Option<&ModelId>,
    ) -> crate::agent::PreparedAgentContext {
        let selection = self
            .requested_agent_model(role, model_override)
            .filter(|requested| {
                self.config
                    .accepted_harness_settings
                    .provider_aliases
                    .contains(&requested.provider)
            })
            .map(|requested| crate::agent::ContextModelSelection {
                requested: requested.clone(),
                resolved: self.resolve_context_model(requested),
            });
        crate::agent::PreparedAgentContext {
            model_override: model_override.cloned(),
            selection,
        }
    }

    /// Rechecks an admitted destination without reranking its alias when
    /// asynchronous startup publication resumes.
    pub(super) fn validate_prepared_agent_context(
        &self,
        role: &str,
        context: &crate::agent::PreparedAgentContext,
    ) -> Result<(), String> {
        if let Some(selection) = &context.selection {
            if !self
                .provider_runtime
                .model_routes
                .contains_key(&selection.resolved)
            {
                return Err(format!(
                    "role `{role}` alias `{}` selects unavailable model `{}`",
                    selection.requested, selection.resolved
                ));
            }
            self.validate_required_tools_for_role_model(role, Some(&selection.resolved))
        } else {
            self.validate_required_tools_for_new_agent(role, context.model_override.as_ref())
        }
    }

    /// Ends only the accepted old context and immediately pins its successor.
    pub(super) fn begin_new_agent_context(&mut self, cid: &AgentId) {
        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
            agent.identity.context_model.get_mut().take();
            agent.dispatch.catalog = None;
        }
        if let Some(agent) = self.agent_runtime.agent_registry.agents.get(cid) {
            let _ = self.model_for_agent_role(agent);
        }
    }

    pub(crate) fn selected_model_params(&self) -> tau_proto::ModelParams {
        self.config
            .selected_model
            .as_ref()
            .map(|model| self.params_for_role_model(&self.config.selected_role, model))
            .unwrap_or_default()
    }

    pub(super) fn params_for_role_model(
        &self,
        role_name: &str,
        model: &ModelId,
    ) -> tau_proto::ModelParams {
        selected_params_for_role(
            &self.provider_runtime.model_info,
            &self.config.available_roles,
            role_name,
            model,
        )
    }

    /// Resolves model parameters for one loaded agent, applying its
    /// runtime-only effort override after the current role defaults.
    pub(super) fn params_for_agent_model(
        &self,
        agent: &Agent,
        model: &ModelId,
    ) -> tau_proto::ModelParams {
        let mut params = self.params_for_role_model(&self.role_name_for_agent(agent), model);
        if let Some(effort) = agent.identity.effort_override {
            let capability = self
                .provider_runtime
                .model_info
                .get(model)
                .map(|info| &info.efforts)
                .cloned()
                .unwrap_or_default();
            params.effort = tau_proto::ReasoningSelection {
                requested: effort,
                effective: capability.select(effort),
            };
        }
        params
    }

    #[cfg(test)]
    pub(super) fn build_system_prompt_for_role(&self, role_name: &str) -> String {
        let model = model_for_role(
            &self.config.accepted_harness_settings.provider_aliases,
            &self.provider_runtime.model_info,
            &self.config.available_roles,
            role_name,
        );
        let specs = self.gather_effective_tool_specs_for_role_model(role_name, model.as_ref());
        self.try_build_system_prompt_for_role_and_agent(
            role_name,
            None,
            None,
            &specs,
            model.as_ref(),
            false,
        )
        .expect("configured role prompt should render")
    }

    #[cfg(test)]
    pub(super) fn build_system_prompt_for_role_preview(
        &self,
        role_name: &str,
        context_agent_id: &tau_proto::AgentId,
    ) -> Result<String, PromptSurfaceError> {
        let model = model_for_role(
            &self.config.accepted_harness_settings.provider_aliases,
            &self.provider_runtime.model_info,
            &self.config.available_roles,
            role_name,
        );
        self.render_prompt_preview(role_name, context_agent_id, model.as_ref(), false)
            .map(|(prompt, _)| prompt)
    }

    /// Project tools before rendering, retaining the same selection for
    /// discovery workdirs.
    pub(super) fn render_prompt_preview(
        &self,
        role_name: &str,
        context_agent_id: &tau_proto::AgentId,
        model: Option<&ModelId>,
        includes_discovery: bool,
    ) -> Result<(String, Vec<tau_proto::ToolSpec>), PromptSurfaceError> {
        let preview_agent_id = crate::parse_agent_id(RENDERED_PROMPT_PREVIEW_AGENT_ID);
        if let Some(model) = model {
            let surface = self.exact_preview_surface(
                role_name,
                &preview_agent_id,
                context_agent_id,
                model,
                includes_discovery,
            )?;
            return Ok((surface.system_prompt, surface.tool_specs));
        }

        let specs = self.provisional_preview_specs(role_name, context_agent_id)?;
        let prompt = self
            .try_build_system_prompt_for_role_and_agent(
                role_name,
                Some(&preview_agent_id),
                Some(context_agent_id),
                &specs,
                None,
                includes_discovery,
            )
            .map_err(PromptSurfaceError::Render)?;
        Ok((prompt, specs))
    }

    /// Resolve and render one provider-visible prompt surface from a single
    /// sorted provider snapshot.
    #[allow(clippy::too_many_arguments)]
    #[cfg(test)]
    pub(super) fn prepare_prompt_surface_for_dispatch(
        &self,
        role_name: &str,
        agent_id: Option<&tau_proto::AgentId>,
        context_agent_id: Option<&tau_proto::AgentId>,
        model: &ModelId,
        hide_tool_capabilities: bool,
        contains_payload_envelope_provenance_projection: bool,
    ) -> Result<(Vec<tau_proto::ToolSpec>, Vec<ToolDefinition>, String), PromptSurfaceError> {
        let surface = self.prepare_prompt_surface_for_dispatch_timed(
            role_name,
            agent_id,
            context_agent_id,
            model,
            hide_tool_capabilities,
            contains_payload_envelope_provenance_projection,
            None,
            None,
        )?;
        Ok((
            surface.tool_specs,
            surface.tool_definitions,
            surface.system_prompt,
        ))
    }

    /// Returns the exact ordinary and hosted tool surface selected by live
    /// dispatch for focused developer-preview parity tests.
    #[cfg(test)]
    pub(super) fn prepare_tool_surface_for_dispatch(
        &self,
        role_name: &str,
        agent_id: &tau_proto::AgentId,
        model: &ModelId,
    ) -> Result<
        (
            Vec<tau_proto::ToolDefinition>,
            Vec<tau_proto::HostedToolDefinition>,
        ),
        PromptSurfaceError,
    > {
        self.prepare_prompt_surface_for_dispatch_timed(
            role_name,
            Some(agent_id),
            Some(agent_id),
            model,
            false,
            false,
            None,
            None,
        )
        .map(MaterializedPromptSurface::into_tool_surface)
    }

    /// The template identity can be synthetic in previews. Always use the
    /// actual context owner for authorization and handoff projection.
    #[allow(clippy::too_many_arguments)]
    fn prepare_prompt_surface_for_dispatch_timed(
        &self,
        role_name: &str,
        template_agent_id: Option<&tau_proto::AgentId>,
        context_agent_id: Option<&tau_proto::AgentId>,
        model: &ModelId,
        hide_tool_capabilities: bool,
        contains_payload_envelope_provenance_projection: bool,
        previous: Option<&CatalogWindow>,
        timing: Option<&PromptMaterializationTiming>,
    ) -> Result<MaterializedPromptSurface, PromptSurfaceError> {
        let stage_started = stage_start(timing);
        let mut providers = self.sorted_prompt_tool_providers();
        let mode = self.codemode(Some(model));
        let mut specs = self.gather_effective_tool_specs_for_role_model_from_providers(
            role_name,
            Some(model),
            &providers,
        );
        let mut withheld_names = HashSet::new();
        self.project_handoff_tools(context_agent_id, &mut specs);
        // Provisioning checks public aliases. Remember the projected name if
        // an identity veto removes either backing needed for the native pair.
        if let Some(role) = self.config.available_roles.get(role_name)
            && role
                .required_tools
                .iter()
                .any(|name| name.as_str() == "web_search_external")
            && let Some(info) = self.provider_runtime.model_info.get(model)
            && specs.iter().any(|spec| {
                self.tool_model_visible_name(spec).as_str() == "web_search"
                    && !self.tool_identity_is_authorized(&spec.name, context_agent_id)
            })
        {
            let mut reachable = specs.clone();
            self.retain_reachable_web_candidates(mode, &role.web_tools, &mut reachable);
            if compile_web_tools(&role.web_tools, info, &reachable)
                .is_ok_and(|compiled| compiled.external_alias.is_some())
            {
                withheld_names.insert(ToolName::new("web_search_external"));
            }
        }
        specs.retain(|spec| {
            if self.tool_identity_is_authorized(&spec.name, context_agent_id) {
                true
            } else {
                withheld_names.insert(self.tool_model_visible_name(spec).clone());
                false
            }
        });
        let mut hosted_tools = Vec::new();
        let mut invocation_policies = HashMap::new();
        // Scope alone does not declare cached/live/context-size semantics.
        // Ordinary provider-owned web tools must be explicitly selected through
        // the existing web policy, not resurrect a disabled native candidate.
        if let Some(role) = self.config.available_roles.get(role_name) {
            specs.retain(|spec| {
                let alias = spec.model_visible_name.as_ref().unwrap_or(&spec.name);
                spec.provider_scope.is_none()
                    || !["web_search", "web_fetch"].contains(&alias.as_str())
                    || declared_web_tool(&role.web_tools, spec)
            });
        }
        if let Some(policy) = self
            .config
            .available_roles
            .get(role_name)
            .map(|role| &role.web_tools)
            && hide_tool_capabilities
        {
            suppress_declared_web_candidates(policy, &mut specs);
        } else if let (Some(policy), Some(model_info)) = (
            self.config
                .available_roles
                .get(role_name)
                .map(|role| &role.web_tools),
            self.provider_runtime.model_info.get(model),
        ) {
            self.retain_reachable_web_candidates(mode, policy, &mut specs);
            let compiled = compile_web_tools(policy, model_info, &specs)
                .map_err(PromptSurfaceError::WebUnavailable)?;
            project_compiled_web_tools(policy, &compiled, &mut specs)
                .map_err(|name| PromptSurfaceError::DuplicateToolName(name.to_string()))?;
            hosted_tools = compiled.hosted_tools;
            invocation_policies = compiled.invocation_policies;
        }
        select_ordinary_backings(&mut specs, &["web_search", "web_fetch"])
            .map_err(|name| PromptSurfaceError::DuplicateToolName(name.to_string()))?;
        if hosted_web_search_collides(&hosted_tools, &specs) {
            return Err(PromptSurfaceError::DuplicateToolName(
                "web_search".to_owned(),
            ));
        }
        if let Some(name) = duplicate_model_visible_tool_name(&specs) {
            return Err(PromptSurfaceError::DuplicateToolName(name.to_string()));
        }
        self.validate_identity_withheld_requirements(mode, role_name, &withheld_names, &specs)?;
        // Keep grant selection identical to an ordinary registration, including
        // scoped alias priority, but exclude it from every invocation surface.
        let route_backings = specs
            .extract_if(.., |spec| spec.is_route_backing_only())
            .collect();
        providers.retain(|provider| !provider.tool.is_route_backing_only());
        let capability_specs = if hide_tool_capabilities {
            Vec::new()
        } else {
            specs.clone()
        };
        let effective_tool_names = self.prompt_capability_selectors(mode, &capability_specs);
        let status_enabled =
            effective_tool_names.contains("status") && self.has_internal_status_capability();
        let attention_enabled = effective_tool_names.contains("request_attention")
            && self.has_internal_capability("request_attention");
        // Hidden tools stay in the frozen invocation surface; publish only
        // visible schemas to the provider.
        let (mut metadata, media_grants) = PromptRenderMetadata::capture(self, Some(model), &specs);
        let tools = self.tool_definitions_with_roles(mode, &specs, &metadata.delegates.hint);
        if let Some(timing) = timing {
            timing.record(
                MaterializationStage::ToolsSchema,
                stage_started
                    .expect("enabled timing has a stage start")
                    .elapsed(),
            );
        }
        metadata.exec_catalog = previous
            .filter(|window| {
                window.hosted == hosted_tools && window.incremental == metadata.incremental_tools()
            })
            .map(|window| window.baseline.clone());
        let rendered = self
            .try_build_system_prompt_for_role_and_agent_with_snapshot_timed(
                role_name,
                template_agent_id,
                context_agent_id,
                &capability_specs,
                Some(model),
                &metadata,
                !hosted_tools.is_empty(),
                contains_payload_envelope_provenance_projection,
                &providers,
                &effective_tool_names,
                timing,
            )
            .map_err(PromptSurfaceError::Render)?;
        Ok(MaterializedPromptSurface {
            exec_catalog: rendered.exec_catalog,
            media_grants,
            route_backings,
            discovery_render: super::prompt_discovery_render::PromptDiscoveryRender {
                revision: context_agent_id
                    .and_then(|id| {
                        self.prompt_coordination
                            .context_discovery
                            .frozen_agents
                            .get(id)
                    })
                    .map_or(0, |frozen| frozen.revision),
                role: role_name.to_owned(),
                metadata,
                capabilities: capability_specs,
                providers: providers.into_iter().cloned().collect(),
                effective_names: effective_tool_names,
                history_provenance: contains_payload_envelope_provenance_projection,
            },
            status_enabled,
            attention_enabled,
            tool_specs: specs,
            tool_definitions: tools,
            hosted_tools,
            invocation_policies,
            system_prompt: rendered.system_prompt,
            reusable_system_prompt_bytes: rendered.reusable_system_prompt_bytes,
            context_size_alerts: rendered.context_size_alerts,
        })
    }

    /// Selects the provisional ordinary tool surface when exact route metadata
    /// is unavailable to developer introspection.
    pub(super) fn prepare_provisional_tool_surface_for_preview(
        &self,
        role_name: &str,
        agent_id: &tau_proto::AgentId,
    ) -> Result<Vec<ToolDefinition>, PromptSurfaceError> {
        let specs = self.provisional_preview_specs(role_name, agent_id)?;
        Ok(self.tool_definitions_from_specs(self.codemode(None), &specs))
    }

    fn provisional_preview_specs(
        &self,
        role_name: &str,
        agent_id: &tau_proto::AgentId,
    ) -> Result<Vec<tau_proto::ToolSpec>, PromptSurfaceError> {
        let mode = self.codemode(None);
        let mut specs = self.gather_effective_tool_specs_for_role_model(role_name, None);
        self.project_handoff_tools(Some(agent_id), &mut specs);
        specs.retain(|spec| self.tool_identity_is_authorized(&spec.name, Some(agent_id)));
        if let Some(policy) = self
            .config
            .available_roles
            .get(role_name)
            .map(|role| &role.web_tools)
        {
            self.retain_reachable_web_candidates(mode, policy, &mut specs);
            let compiled = compile_provisional_web_tools(policy, &specs);
            project_compiled_web_tools(policy, &compiled, &mut specs)
                .map_err(|name| PromptSurfaceError::DuplicateToolName(name.to_string()))?;
        }
        select_ordinary_backings(&mut specs, &["web_search", "web_fetch"])
            .map_err(|name| PromptSurfaceError::DuplicateToolName(name.to_string()))?;
        if let Some(name) = duplicate_model_visible_tool_name(&specs) {
            return Err(PromptSurfaceError::DuplicateToolName(name.to_string()));
        }
        Ok(specs)
    }

    /// Resolves the same exact-route surface as live dispatch for a developer
    /// preview, failing explicitly when route metadata is unavailable.
    pub(super) fn prepare_prompt_surface_for_preview(
        &self,
        role_name: &str,
        context_agent_id: &tau_proto::AgentId,
        model: &ModelId,
    ) -> Result<MaterializedPromptSurface, PromptSurfaceError> {
        self.exact_preview_surface(role_name, context_agent_id, context_agent_id, model, false)
    }

    fn exact_preview_surface(
        &self,
        role_name: &str,
        template_agent_id: &tau_proto::AgentId,
        context_agent_id: &tau_proto::AgentId,
        model: &ModelId,
        includes_discovery: bool,
    ) -> Result<MaterializedPromptSurface, PromptSurfaceError> {
        if !self.provider_runtime.model_info.contains_key(model) {
            return Err(PromptSurfaceError::WebUnavailable(format!(
                "cannot preview provider-visible tools for exact route `{model}`: model capability metadata is unavailable"
            )));
        }
        self.prepare_prompt_surface_for_dispatch_timed(
            role_name,
            Some(template_agent_id),
            Some(context_agent_id),
            model,
            false,
            includes_discovery,
            None,
            None,
        )
    }

    pub(super) fn try_build_system_prompt_for_role_and_agent(
        &self,
        role_name: &str,
        agent_id: Option<&tau_proto::AgentId>,
        context_agent_id: Option<&tau_proto::AgentId>,
        tool_specs: &[tau_proto::ToolSpec],
        model: Option<&ModelId>,
        contains_payload_envelope_provenance_projection: bool,
    ) -> Result<String, handlebars::RenderError> {
        let providers = self.sorted_prompt_tool_providers();
        let effective_tool_names =
            self.prompt_capability_selectors(self.codemode(model), tool_specs);
        let (metadata, _) = PromptRenderMetadata::capture(self, model, tool_specs);
        self.try_build_system_prompt_for_role_and_agent_with_snapshot(
            role_name,
            agent_id,
            context_agent_id,
            tool_specs,
            model,
            &metadata,
            false,
            contains_payload_envelope_provenance_projection,
            &providers,
            &effective_tool_names,
        )
        .map(|rendered| rendered.system_prompt)
    }

    /// Render with the dispatch-owned sorted provider and effective-name
    /// snapshots rather than re-reading and re-sorting the live registry.
    #[allow(clippy::too_many_arguments)]
    fn try_build_system_prompt_for_role_and_agent_with_snapshot(
        &self,
        role_name: &str,
        agent_id: Option<&tau_proto::AgentId>,
        context_agent_id: Option<&tau_proto::AgentId>,
        tool_specs: &[tau_proto::ToolSpec],
        model: Option<&ModelId>,
        metadata: &PromptRenderMetadata,
        hosted_search: bool,
        contains_payload_envelope_provenance_projection: bool,
        providers: &[&tau_core::ToolProvider],
        effective_tool_names: &HashSet<ToolName>,
    ) -> Result<RenderedRolePrompt, handlebars::RenderError> {
        self.try_build_system_prompt_for_role_and_agent_with_snapshot_timed(
            role_name,
            agent_id,
            context_agent_id,
            tool_specs,
            model,
            metadata,
            hosted_search,
            contains_payload_envelope_provenance_projection,
            providers,
            effective_tool_names,
            None,
        )
    }

    /// Timed form that separates prompt-input projection from Handlebars work.
    #[allow(clippy::too_many_arguments)]
    fn try_build_system_prompt_for_role_and_agent_with_snapshot_timed(
        &self,
        role_name: &str,
        agent_id: Option<&tau_proto::AgentId>,
        context_agent_id: Option<&tau_proto::AgentId>,
        tool_specs: &[tau_proto::ToolSpec],
        model: Option<&ModelId>,
        metadata: &PromptRenderMetadata,
        hosted_search: bool,
        contains_payload_envelope_provenance_projection: bool,
        providers: &[&tau_core::ToolProvider],
        effective_tool_names: &HashSet<ToolName>,
        timing: Option<&PromptMaterializationTiming>,
    ) -> Result<RenderedRolePrompt, handlebars::RenderError> {
        let stage_started = stage_start(timing);
        if let Some(name) = duplicate_model_visible_tool_name(tool_specs) {
            return Err(handlebars::RenderError::from(
                handlebars::RenderErrorReason::Other(format!(
                    "effective tool surface contains duplicate model-visible name `{name}`"
                )),
            ));
        }
        let selection = self.codemode_selection(model);
        let mode = selection.mode;
        let visible_workdir_contributors = providers
            .iter()
            .copied()
            .filter(|provider| {
                provider
                    .tool
                    .tags
                    .iter()
                    .any(|tag| tag.as_str() == "shell:workdir")
                    && effective_tool_names.contains(&provider.tool.name)
            })
            .map(|provider| provider.connection_id.clone())
            .collect::<HashSet<_>>();
        let system_template = self.system_template_for_role(role_name)?;
        let skills = context_agent_id
            .and_then(|agent_id| {
                self.prompt_coordination
                    .context_discovery
                    .frozen_agents
                    .get(agent_id)
            })
            .map_or(
                &self.prompt_coordination.context_discovery.skills,
                |snapshot| &snapshot.skills,
            );
        let role_group = self.role_group_name_for_role(role_name);
        let visible_skills = skills
            .iter()
            .filter(|(_, skill)| skill.visibility.allows(role_name, &role_group))
            .map(|(name, skill)| (name.clone(), skill.clone()))
            .collect::<HashMap<_, _>>();
        let skills = &visible_skills;
        let payload_envelope_provenance_notice = contains_payload_envelope_provenance_projection
            .then(payload_envelope_provenance_notice);
        let template_context = match agent_id {
            Some(agent_id) => RolePromptTemplateContext::for_agent(role_name, agent_id),
            None => RolePromptTemplateContext::for_role(role_name),
        }
        .with_role_group(&role_group)
        .with_session_cwd(&self.session_runtime.project_root)
        .with_model(model, &metadata.tags)
        .with_payload_envelope_provenance_notice(payload_envelope_provenance_notice.as_deref());
        let agent_context = self
            .prompt_coordination
            .context_discovery
            .agent_context
            .template_value_projected(context_agent_id, |key, contributor, value| {
                if key.as_ref() == "workdir" && !visible_workdir_contributors.contains(contributor)
                {
                    return None;
                }
                // Only replace our own contribution, using the same quota
                // snapshot as the original tool description even on refresh.
                if key.as_ref() == "delegate_roles"
                    && contributor == crate::harness::harness_connection_id()
                {
                    return Some(metadata.delegates.context.clone());
                }
                Some(value.clone())
            });
        // Keep the full role surface for the exec catalog, but expose only
        // direct calls to template capability checks.
        // Hosted search has a visible name but no ordinary registration.
        let mut direct = tool_specs
            .iter()
            .filter(|spec| {
                effective_tool_names.contains(&spec.name) && !self.is_model_hidden_tool(spec)
            })
            .map(|spec| self.tool_model_visible_name(spec).to_string())
            .chain(hosted_search.then(|| "web_search".to_owned()))
            .peekable();
        let parallel = metadata.parallel_tool_calls && direct.peek().is_some();
        let mut capabilities = path_crate_prompt::PromptCapabilities::new(
            direct,
            metadata.enabled.iter().cloned(),
            metadata.active.iter().cloned(),
        )
        .with_parallel_tool_calls(parallel);
        // During discovery refresh the snapshot is frozen, but catalog
        // eligibility still consults the live registry. Record actual owners.
        let mut catalog_shell_owners = HashMap::new();
        let mut exec_catalog = ExecCatalog {
            interpreter: selection.interpreter,
            ..Default::default()
        };
        capabilities.tools.exec_only = mode == Codemode::ExecOnly;
        if effective_tool_names.contains(&ToolName::new(crate::codemode::NAME)) {
            capabilities.tools.exec_scheme = selection.interpreter == Interpreter::Scheme;
            let mut shell_example: Option<(&ToolName, &str)> = None;
            for spec in tool_specs
                .iter()
                .filter(|spec| self.exec_catalog_candidate(spec))
            {
                let Some(provider) = self
                    .tool_routing
                    .registry
                    .resolve_provider(spec.name.as_str())
                else {
                    continue;
                };
                let Some(projection) = self.exec_eligible(spec, provider, context_agent_id) else {
                    continue;
                };
                let alias = self.tool_model_visible_name(spec);
                if spec.tags.iter().any(|tag| tag.as_str() == "shell:exec") {
                    catalog_shell_owners.insert(spec.name.clone(), provider.connection_id.clone());
                }
                // Same public names as the Python worker's is_bare_tool.
                if selection.interpreter == Interpreter::Python
                    && matches!(
                        alias.as_str(),
                        "read"
                            | "write"
                            | "edit"
                            | "apply_patch"
                            | "bash"
                            | "shell"
                            | "exec_command"
                    )
                {
                    capabilities.tools.exec_bare_tools.push(alias.to_string());
                }
                capabilities.tools.exec_status |= self.is_status_capability(spec);
                capabilities.tools.exec_attention |= spec.name.as_str() == "request_attention"
                    && self.has_internal_capability("request_attention");
                capabilities.tools.exec_cancel |= spec.name.as_str() == "cancel";
                capabilities.tools.exec_skill |= spec.name.as_str() == "skill";
                capabilities.tools.exec_agent_start |= spec.name.as_str() == "agent_start";
                capabilities.tools.exec_dir_lock |=
                    spec.tags.iter().any(|tag| tag.as_str() == "shell:lock");
                if projection.output == OutputMode::Shell
                    && spec.tags.iter().any(|tag| tag.as_str() == "shell:exec")
                {
                    let command_arg = if spec
                        .parameters
                        .as_ref()
                        .and_then(|schema| schema.get("required"))
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(|required| required.iter().any(|name| name == "cmd"))
                    {
                        "cmd"
                    } else {
                        "command"
                    };
                    // Keep the generic shell example when both dialects are
                    // granted.
                    let key = (command_arg == "cmd", alias.as_str());
                    if shell_example
                        .is_none_or(|(current, arg)| key < (arg == "cmd", current.as_str()))
                    {
                        shell_example = Some((alias, command_arg));
                    }
                }
                let signature = self.exec_signature(
                    alias,
                    spec,
                    projection.suffix,
                    selection.interpreter,
                    Some(&metadata.delegates.hint),
                );
                exec_catalog.aliases.insert(
                    alias.to_string(),
                    ExecCatalogEntry {
                        signature,
                        connection: provider.connection_id.clone(),
                        spec: spec.clone(),
                        group: provider.tool_group.as_ref().map(|group| group.name.clone()),
                    },
                );
            }
            exec_catalog.discovery = self.discovery_line(selection, tool_specs);
            let media = super::discovery_tool::media_help(selection.interpreter, &metadata.media);
            if mode == Codemode::ExecOnly {
                exec_catalog.media = media;
            } else {
                // Hybrid guidance remains live, independent of catalog pinning.
                capabilities.tools.exec_media = media;
            }
            let baseline = metadata
                .exec_catalog
                .clone()
                .unwrap_or_else(|| exec_catalog.baseline());
            capabilities.tools.exec_catalog = baseline.full;
            capabilities.tools.exec_display = baseline.display;
            if mode == Codemode::ExecOnly {
                capabilities.tools.exec_media = baseline.media;
            }
            capabilities.tools.exec_bare_tools.sort_unstable();
            capabilities.tools.exec_shell_bare = shell_example.is_some_and(|(alias, _)| {
                capabilities
                    .tools
                    .exec_bare_tools
                    .iter()
                    .any(|name| name == alias.as_str())
            });
            capabilities.tools.print_image = metadata.media.contains(&tau_proto::ToolMedia::Image);
            capabilities.tools.audio = metadata.media.contains(&tau_proto::ToolMedia::Audio);
            if let Some((alias, command_arg)) = shell_example {
                capabilities.tools.exec_shell = Some(alias.to_string());
                capabilities.tools.exec_shell_command_arg = Some(command_arg);
            }
        }
        let (prompt_fragments, tool_prompt_fragments) = self
            .gather_prompt_fragment_groups_for_role_snapshot(
                selection,
                role_name,
                providers,
                effective_tool_names,
                &catalog_shell_owners,
            );
        if let Some(timing) = timing {
            timing.record(
                MaterializationStage::FragmentsSkillsContext,
                stage_started
                    .expect("enabled timing has a stage start")
                    .elapsed(),
            );
        }
        let stage_started = stage_start(timing);
        let configured_alerts = self
            .config
            .available_roles
            .get(role_name)
            .map(|role| {
                role.context_size_alerts
                    .iter()
                    .filter(|(_, alert)| alert.enable)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let alert_templates = configured_alerts
            .iter()
            .map(|(_, alert)| alert.message.as_str())
            .collect::<Vec<_>>();
        let rendered = try_build_system_prompt_and_additional_templates_with_engine(
            &self
                .prompt_coordination
                .context_discovery
                .prompt_template_engine,
            system_template,
            skills,
            &prompt_fragments,
            &tool_prompt_fragments,
            agent_context,
            template_context,
            capabilities,
            &alert_templates,
        )
        .map(|rendered| {
            let context_size_alerts = configured_alerts
                .into_iter()
                .zip(rendered.additional)
                .filter_map(|((name, alert), message)| {
                    message.map(|message| {
                        let mut alert = alert.clone();
                        alert.message = message;
                        (name.clone(), alert)
                    })
                })
                .collect();
            let mut system_prompt = rendered.system_prompt;
            if let Some(diagnostics) = context_agent_id
                .and_then(|id| self.session_runtime.agent_store.agent(id.as_str()))
                .and_then(|tree| tree.initialization_context())
                .map(|context| &context.discovery_diagnostics)
                .filter(|diagnostics| !diagnostics.is_empty())
            {
                system_prompt.push_str("\n\n### Discovery status\n");
                for diagnostic in diagnostics {
                    system_prompt.push_str("\n- ");
                    system_prompt.push_str(diagnostic);
                }
            }
            RenderedRolePrompt {
                exec_catalog,
                system_prompt,
                reusable_system_prompt_bytes: rendered.reusable_system_prompt_bytes,
                context_size_alerts,
            }
        });
        if let Some(timing) = timing {
            timing.record(
                MaterializationStage::HandlebarsRender,
                stage_started
                    .expect("enabled timing has a stage start")
                    .elapsed(),
            );
        }
        rendered
    }

    pub(super) fn system_template_for_role(
        &self,
        role_name: &str,
    ) -> Result<&str, handlebars::RenderError> {
        let template_name = self
            .config
            .available_roles
            .get(role_name)
            .and_then(|role| role.prompt_override.as_deref())
            .unwrap_or(BUILT_IN_SYSTEM_TEMPLATE_NAME);
        self.prompt_coordination
            .context_discovery
            .system_prompt_templates
            .get(template_name)
            .map(String::as_str)
            .ok_or_else(|| {
                handlebars::RenderError::from(handlebars::RenderErrorReason::Other(format!(
                    "unknown system prompt template `{template_name}`"
                )))
            })
    }

    #[cfg(test)]
    pub(super) fn gather_prompt_fragments(&self) -> Vec<PromptFragment> {
        self.gather_prompt_fragments_for_role(&self.config.selected_role)
    }

    #[cfg(test)]
    pub(super) fn gather_prompt_fragments_for_role(&self, role_name: &str) -> Vec<PromptFragment> {
        let (fragments, tool_fragments) = self.gather_sourced_prompt_fragment_groups(role_name);
        sorted_prompt_fragments(fragments.into_iter().chain(tool_fragments.into_iter().map(
            |sourced| SourcedPromptFragment {
                source: sourced.source,
                fragment: sourced.fragment,
            },
        )))
    }

    /// Gather ordered fragments from an already-sorted provider snapshot.
    fn gather_prompt_fragment_groups_for_role_snapshot(
        &self,
        selection: CodemodeSelection,
        role_name: &str,
        providers: &[&tau_core::ToolProvider],
        effective_tool_names: &HashSet<ToolName>,
        catalog_shell_owners: &HashMap<ToolName, tau_proto::ConnectionId>,
    ) -> (Vec<PromptFragment>, Vec<ToolPromptFragment>) {
        let (fragments, tool_fragments) = self
            .gather_sourced_prompt_fragment_groups_for_provider_snapshot(
                selection,
                role_name,
                providers,
                Some(effective_tool_names),
                catalog_shell_owners,
            );
        (
            sorted_prompt_fragments(fragments),
            sorted_tool_prompt_fragments(tool_fragments),
        )
    }

    #[cfg(test)]
    pub(super) fn gather_sourced_prompt_fragment_groups(
        &self,
        role_name: &str,
    ) -> (Vec<SourcedPromptFragment>, Vec<SourcedToolPromptFragment>) {
        self.gather_sourced_prompt_fragment_groups_for_specs(role_name, None)
    }

    #[cfg(test)]
    pub(super) fn gather_sourced_prompt_fragment_groups_for_specs(
        &self,
        role_name: &str,
        effective_specs: Option<&[tau_proto::ToolSpec]>,
    ) -> (Vec<SourcedPromptFragment>, Vec<SourcedToolPromptFragment>) {
        let providers = self.sorted_prompt_tool_providers();
        let effective_tool_names = effective_specs.map(|specs| {
            specs
                .iter()
                .map(|spec| spec.name.clone())
                .collect::<HashSet<_>>()
        });
        self.gather_sourced_prompt_fragment_groups_for_provider_snapshot(
            self.codemode_selection(self.config.selected_model.as_ref()),
            role_name,
            &providers,
            effective_tool_names.as_ref(),
            &HashMap::new(),
        )
    }

    /// Gather sourced fragments without taking another provider-registry
    /// snapshot.
    fn gather_sourced_prompt_fragment_groups_for_provider_snapshot(
        &self,
        selection: CodemodeSelection,
        role_name: &str,
        providers: &[&tau_core::ToolProvider],
        effective_tool_names: Option<&HashSet<ToolName>>,
        catalog_shell_owners: &HashMap<ToolName, tau_proto::ConnectionId>,
    ) -> (Vec<SourcedPromptFragment>, Vec<SourcedToolPromptFragment>) {
        let provider_enabled = |provider: &tau_core::ToolProvider| {
            !provider.tool.is_route_backing_only()
                && effective_tool_names.map_or_else(
                    || self.is_tool_provider_enabled_for_role(provider, role_name),
                    |names| names.contains(&provider.tool.name),
                )
        };
        let shell_workdir_visible = providers.iter().any(|provider| {
            provider_enabled(provider)
                && provider
                    .tool
                    .tags
                    .iter()
                    .any(|tag| tag.as_str() == "shell:workdir")
        });
        let mut shell_aliases = HashMap::<_, BTreeSet<_>>::new();
        for provider in providers {
            let spec = &provider.tool;
            if spec.tags.iter().any(|tag| tag.as_str() == "shell:exec")
                && !self.is_model_hidden_tool(spec)
                && (provider_enabled(provider)
                    || catalog_shell_owners.get(&spec.name) == Some(&provider.connection_id))
            {
                shell_aliases
                    .entry(&provider.connection_id)
                    .or_default()
                    .insert(self.tool_model_visible_name(spec).as_str());
            }
        }
        let mut fragments: Vec<_> = self
            .prompt_coordination
            .context_discovery
            .prompt_fragments
            .iter()
            .flat_map(|(connection_id, fragments)| {
                fragments
                    .values()
                    .map(move |fragment| SourcedPromptFragment {
                        source: PromptFragmentSource::Extension {
                            connection_id: connection_id.clone(),
                        },
                        fragment: fragment.clone(),
                    })
            })
            .collect();
        let mut saw_shell_workdir_fragment = false;
        fragments.retain_mut(|sourced| {
            let PromptFragmentSource::Extension { connection_id } = &sourced.source else {
                return true;
            };
            if sourced.fragment.name == "shell.allowlist" {
                let Some(aliases) = shell_aliases.get(connection_id) else {
                    return false;
                };
                if sourced.fragment.template.trim().is_empty() {
                    return false;
                }
                let aliases = aliases
                    .iter()
                    .map(|name| format!("`{name}`"))
                    .collect::<Vec<_>>()
                    .join(", ");
                sourced.fragment.template = tau_proto::PromptContent::new(format!(
                    "### Shell command allowlist ({aliases})\n\n{}",
                    sourced.fragment.template.as_str()
                ));
                return true;
            }
            if sourced.fragment.name != "shell.workdir" {
                return true;
            }
            if !shell_workdir_visible {
                return false;
            }
            if saw_shell_workdir_fragment {
                false
            } else {
                saw_shell_workdir_fragment = true;
                true
            }
        });
        if let Some(role) = self.config.available_roles.get(role_name) {
            fragments.extend(role.prompt_fragments.iter().map(|fragment| {
                SourcedPromptFragment {
                    source: PromptFragmentSource::RoleConfig {
                        role_name: role_name.to_owned(),
                    },
                    fragment: PromptFragment::new(
                        fragment.name.clone(),
                        fragment.priority,
                        fragment.text.clone(),
                    )
                    .with_section(fragment.section.unwrap_or(tau_proto::PromptSection::Role)),
                }
            }));
        }
        let enabled_group_keys = providers
            .iter()
            .filter(|provider| {
                provider_enabled(provider) && !self.is_model_hidden_tool(&provider.tool)
            })
            .filter_map(|provider| {
                provider
                    .tool_group
                    .as_ref()
                    .map(|group| (provider.connection_id.clone(), group.name.clone()))
            })
            .collect::<HashSet<_>>();
        let mut seen_group_fragments = HashSet::new();
        let mut tool_fragments = Vec::new();
        for provider in providers.iter().copied() {
            if self.is_model_hidden_tool(&provider.tool) {
                if provider_enabled(provider)
                    && let Some(fragment) = &provider.prompt_fragment
                {
                    fragments.push(SourcedPromptFragment {
                        source: PromptFragmentSource::Tool {
                            connection_id: provider.connection_id.clone(),
                        },
                        fragment: fragment.clone().with_section(
                            fragment.section.unwrap_or(tau_proto::PromptSection::Tools),
                        ),
                    });
                }
                continue;
            }
            let tool_prompt_repeated_by_group = provider
                .tool_group
                .as_ref()
                .and_then(|group| group.prompt_fragment.as_ref())
                .is_some_and(|group_fragment| {
                    provider
                        .prompt_fragment
                        .as_ref()
                        .is_some_and(|tool_fragment| tool_fragment.name == group_fragment.name)
                });
            if !tool_prompt_repeated_by_group
                && provider_enabled(provider)
                && let Some(fragment) = tool_prompt_fragment(provider, selection)
            {
                tool_fragments.push(SourcedToolPromptFragment {
                    source: PromptFragmentSource::Tool {
                        connection_id: provider.connection_id.clone(),
                    },
                    tool_name: self.tool_model_visible_name(&provider.tool).clone(),
                    fragment,
                });
            }
            if let Some(group) = &provider.tool_group
                && let Some(fragment) = &group.prompt_fragment
                && enabled_group_keys
                    .contains(&(provider.connection_id.clone(), group.name.clone()))
                && seen_group_fragments.insert((
                    provider.connection_id.clone(),
                    group.name.clone(),
                    fragment.name.clone(),
                ))
            {
                tool_fragments.push(SourcedToolPromptFragment {
                    source: PromptFragmentSource::Tool {
                        connection_id: provider.connection_id.clone(),
                    },
                    tool_name: ToolName::new(group.name.as_str()),
                    fragment: fragment.clone(),
                });
            }
        }
        (fragments, tool_fragments)
    }

    /// Check that the internal `status` tool still owns its capability.
    pub(super) fn has_internal_status_capability(&self) -> bool {
        self.has_internal_capability("status")
    }

    /// Check that a trailer selector still routes to the internal tool owner.
    pub(super) fn has_internal_capability(&self, name: &str) -> bool {
        self.tool_routing
            .registry
            .resolve_provider(name)
            .is_some_and(|owner| owner.kind == tau_core::ToolProviderKind::Internal)
    }

    /// Identify the registration reserved for role-controlled status reporting.
    pub(super) fn is_status_capability(&self, spec: &tau_proto::ToolSpec) -> bool {
        spec.name.as_str() == "status" && self.has_internal_status_capability()
    }

    /// Hidden trailer controls have a nested form but no direct selector.
    pub(super) fn exec_catalog_candidate(&self, spec: &tau_proto::ToolSpec) -> bool {
        !self.is_model_hidden_tool(spec)
            || matches!(spec.name.as_str(), "status" | "request_attention")
    }

    fn is_model_hidden_tool(&self, spec: &tau_proto::ToolSpec) -> bool {
        self.tool_routing.hidden_internal_tools.contains(&spec.name)
            && self.has_internal_capability(spec.name.as_str())
    }

    /// Select the web winner only from backings the model can actually use.
    fn retain_reachable_web_candidates(
        &self,
        mode: Codemode,
        policy: &tau_config::WebToolsPolicy,
        specs: &mut Vec<tau_proto::ToolSpec>,
    ) {
        if mode == Codemode::ExecOnly {
            let granted = has_exec_tool(specs);

            specs.retain(|spec| {
                !declared_web_tool(policy, spec)
                    || (granted && self.exec_registration(spec).is_some())
            });
        }
    }

    fn codemode(&self, model: Option<&ModelId>) -> Codemode {
        self.codemode_selection(model).mode
    }

    fn codemode_selection(&self, model: Option<&ModelId>) -> CodemodeSelection {
        self.config
            .accepted_harness_settings
            .startup
            .codemode
            .resolve(model.map(|id| (id.provider.as_str(), id.model.as_str())))
    }

    /// Look up the admitted outer call, never the agent's current model.
    pub(crate) fn exec_selection(&self, id: &tau_proto::ToolCallId) -> Option<CodemodeSelection> {
        let runtime = &self.prompt_coordination.prompt_runtime;
        let prompt = runtime.tool_call_prompt(id)?;
        runtime.tool_routing.codemode.get(prompt).copied()
    }

    /// Pending calls retain the interface selected before the provider
    /// responded.
    pub(super) fn prompt_codemode(&self, prompt: &AgentPromptId) -> Codemode {
        self.prompt_selection(prompt).mode
    }

    pub(super) fn prompt_selection(&self, prompt: &AgentPromptId) -> CodemodeSelection {
        self.prompt_coordination
            .prompt_runtime
            .tool_routing
            .codemode
            .get(prompt)
            .copied()
            .unwrap_or_else(|| self.codemode_selection(None))
    }

    /// Exclusive codemode exposes exec and the authorized native controls.
    /// Hosted tools are selected separately from registered tools.
    pub(super) fn direct_tool(&self, mode: Codemode, spec: &tau_proto::ToolSpec) -> bool {
        let name = spec.name.as_str();
        mode != Codemode::ExecOnly
            || name == crate::codemode::NAME
            || (matches!(
                name,
                WAIT_TOOL_NAME
                    | "compact"
                    | "agent_compact"
                    | crate::shutdown_tool::SHUTDOWN_TOOL_NAME
            ) && self.has_internal_capability(name))
    }

    /// Select direct tools and hidden controls for tool prompt fragments.
    /// Keep the specs intact for the separate exec catalog projection.
    fn prompt_capability_selectors(
        &self,
        mode: Codemode,
        specs: &[tau_proto::ToolSpec],
    ) -> HashSet<ToolName> {
        specs
            .iter()
            .filter(|spec| self.direct_tool(mode, spec) || self.is_model_hidden_tool(spec))
            .map(|spec| spec.name.clone())
            .collect()
    }

    pub(super) fn tool_definitions_from_specs(
        &self,
        mode: Codemode,
        specs: &[tau_proto::ToolSpec],
    ) -> Vec<ToolDefinition> {
        self.tool_definitions_with_roles(mode, specs, &self.delegate_catalog().hint)
    }

    fn tool_definitions_with_roles(
        &self,
        mode: Codemode,
        specs: &[tau_proto::ToolSpec],
        hint: &str,
    ) -> Vec<ToolDefinition> {
        specs
            .iter()
            .filter(|spec| self.direct_tool(mode, spec) && !self.is_model_hidden_tool(spec))
            .map(|spec| ToolDefinition {
                name: spec.name.clone(),
                model_visible_name: spec.model_visible_name.clone(),
                description: spec.description.clone().map(|mut description| {
                    self.append_search_guidance(
                        self.tool_model_visible_name(spec),
                        spec,
                        &mut description,
                    );
                    if spec.name.as_str() == "agent_start" {
                        description.push_str(hint);
                    }
                    description
                }),
                tool_type: spec.tool_type,
                parameters: spec.parameters.clone(),
                format: spec.format.clone(),
            })
            .collect()
    }

    #[cfg(test)]
    pub(super) fn gather_tool_definitions_for_role(&self, role_name: &str) -> Vec<ToolDefinition> {
        let model = model_for_role(
            &self.config.accepted_harness_settings.provider_aliases,
            &self.provider_runtime.model_info,
            &self.config.available_roles,
            role_name,
        );
        let mode = self.codemode(model.as_ref());
        let specs = self.gather_effective_tool_specs_for_role_model(role_name, model.as_ref());
        self.tool_definitions_from_specs(mode, &specs)
    }

    /// Check opt-in registered-tool requirements against the current effective
    /// role/model surface, not declarations or a historical prompt snapshot.
    /// Hosted capabilities are not registered tools and cannot satisfy this
    /// list.
    pub(super) fn validate_required_tools_for_role_model(
        &self,
        role_name: &str,
        model: Option<&ModelId>,
    ) -> Result<(), String> {
        let Some(role) = self.config.available_roles.get(role_name) else {
            return Ok(());
        };
        if role.required_tools.is_empty() {
            return Ok(());
        }
        // As in dispatch, select scoped aliases before checking whether the
        // winner is callable. A shadowed generic cannot meet a requirement.
        let providers = self.sorted_prompt_tool_providers();
        let mut specs = self.gather_effective_tool_specs_for_role_model_from_providers(
            role_name, model, &providers,
        );
        specs.retain(|spec| !self.is_model_hidden_tool(spec));

        specs.retain(|spec| {
            let alias = self.tool_model_visible_name(spec);
            spec.provider_scope.is_none()
                || !["web_search", "web_fetch"].contains(&alias.as_str())
                || declared_web_tool(&role.web_tools, spec)
        });
        let mode = self.codemode(model);
        self.retain_reachable_web_candidates(mode, &role.web_tools, &mut specs);
        if let Some(info) = model.and_then(|model| self.provider_runtime.model_info.get(model)) {
            let compiled = compile_web_tools(&role.web_tools, info, &specs)
                .map_err(|error| format!("role `{role_name}` tools unavailable: {error:?}"))?;
            project_compiled_web_tools(&role.web_tools, &compiled, &mut specs)
                .map_err(|name| format!("role `{role_name}` has ambiguous tool `{name}`"))?;
        }
        select_ordinary_backings(&mut specs, &["web_search", "web_fetch"])
            .map_err(|name| format!("role `{role_name}` has ambiguous tool `{name}`"))?;
        let missing = role
            .required_tools
            .iter()
            .filter(|name| !self.required_tool_available(mode, &specs, name))
            .map(|name| format!("`{name}`"))
            .collect::<Vec<_>>();
        if missing.is_empty() {
            return Ok(());
        }
        Err(format!(
            "role `{role_name}` cannot start: required tool(s) unavailable: {}; \
             connect/fix the tool extension and check role tool policy and model support, \
             or remove the requirement from `required_tools`",
            missing.join(", ")
        ))
    }

    /// Check the backing that won selection, including after an identity veto
    /// makes a different backing win for the same public name.
    fn required_tool_available(
        &self,
        mode: Codemode,
        specs: &[tau_proto::ToolSpec],
        name: &ToolName,
    ) -> bool {
        let nested_available = mode != Codemode::ExecOnly || has_exec_tool(specs);
        specs.iter().any(|spec| {
            self.tool_model_visible_name(spec) == name
                && !spec.is_route_backing_only()
                && (self.direct_tool(mode, spec)
                    || (nested_available && self.exec_registration(spec).is_some()))
        })
    }

    /// Reject only requirements removed by the opt-in identity veto, preserving
    /// the existing provisioning-only semantics for disconnected ordinary
    /// tools.
    fn validate_identity_withheld_requirements(
        &self,
        mode: Codemode,
        role_name: &str,
        withheld_names: &HashSet<ToolName>,
        specs: &[tau_proto::ToolSpec],
    ) -> Result<(), PromptSurfaceError> {
        let Some(role) = self.config.available_roles.get(role_name) else {
            return Ok(());
        };
        // Withholding exec also withholds every nested tool.
        // A different registration may share the public name `exec`.
        let exec_withheld = mode == Codemode::ExecOnly
            && withheld_names.contains(crate::codemode::NAME)
            && !has_exec_tool(specs);
        let missing = role
            .required_tools
            .iter()
            .filter(|name| {
                (exec_withheld || withheld_names.contains(*name))
                    && !self.required_tool_available(mode, specs, name)
            })
            .map(|name| format!("`{name}`"))
            .collect::<Vec<_>>();
        if missing.is_empty() {
            return Ok(());
        }
        Err(PromptSurfaceError::RequiredToolsUnavailable(format!(
            "role `{role_name}` cannot dispatch: required tool(s) restricted to the available canonical session main: {}",
            missing.join(", ")
        )))
    }

    /// Checks fixed role models before enqueue/startup. Alias roles defer
    /// provider-sensitive checks to their actual context's admission.
    pub(super) fn validate_required_tools_for_role(&self, role_name: &str) -> Result<(), String> {
        if self.role_uses_provider_alias(role_name) {
            return Ok(());
        }
        let model = model_for_role(
            &self.config.accepted_harness_settings.provider_aliases,
            &self.provider_runtime.model_info,
            &self.config.available_roles,
            role_name,
        );
        self.validate_required_tools_for_role_model(role_name, model.as_ref())
    }

    /// Match dispatch's override fallback when admitting a new UI agent.
    pub(super) fn validate_required_tools_for_new_agent(
        &self,
        role_name: &str,
        model_override: Option<&ModelId>,
    ) -> Result<(), String> {
        if let Some(model) =
            model_override.filter(|model| self.provider_runtime.model_routes.contains_key(*model))
        {
            return self.validate_required_tools_for_role_model(role_name, Some(model));
        }
        self.validate_required_tools_for_role(role_name)
    }

    /// Fail fresh or resumed startup before initialization or replay can
    /// dispatch agents whose configured required tools are absent. Restored
    /// agents retain their own role/model selection rather than inheriting
    /// the startup role.
    pub(super) fn validate_startup_required_tools(&self) -> Result<(), HarnessError> {
        self.validate_required_tools_for_role(&self.config.selected_role)
            .map_err(HarnessError::Participant)?;
        for agent in self.agent_runtime.agent_registry.agents.values() {
            let role = self.role_name_for_agent(agent);
            let model = self.model_for_agent_role(agent);
            self.validate_required_tools_for_role_model(&role, model.as_ref())
                .map_err(HarnessError::Participant)?;
        }
        Ok(())
    }

    /// Both model capability and a provider that understands the new variants
    /// are required.
    pub(super) fn supports_audio_results(&self, model: &ModelId) -> bool {
        self.provider_runtime
            .model_info
            .get(model)
            .is_some_and(|info| {
                info.tags
                    .iter()
                    .any(|tag| tag.as_str() == tau_proto::AUDIO_RESULTS_TAG)
            })
            && self
                .provider_runtime
                .model_routes
                .get(model)
                .and_then(|connection| self.runtime_io.bus.protocol_version(connection))
                .is_some_and(|version| {
                    version.major == tau_proto::AUDIO_PROTOCOL.major
                        && version >= tau_proto::AUDIO_PROTOCOL
                })
    }

    pub(super) fn gather_effective_tool_specs_for_role_model(
        &self,
        role_name: &str,
        model: Option<&ModelId>,
    ) -> Vec<tau_proto::ToolSpec> {
        let providers = self.sorted_prompt_tool_providers();
        let mut specs = self.gather_effective_tool_specs_for_role_model_from_providers(
            role_name, model, &providers,
        );
        specs.retain(|spec| !spec.is_route_backing_only());
        specs
    }

    /// Resolve effective tool specs from one already-sorted provider snapshot.
    fn gather_effective_tool_specs_for_role_model_from_providers(
        &self,
        role_name: &str,
        model: Option<&ModelId>,
        providers: &[&tau_core::ToolProvider],
    ) -> Vec<tau_proto::ToolSpec> {
        let model_info = model.and_then(|model| self.provider_runtime.model_info.get(model));
        let supported_tool_types = model_info.map(|info| info.supported_tool_types.as_slice());
        let raw_exec = |provider: &tau_core::ToolProvider| {
            provider.kind == tau_core::ToolProviderKind::Internal
                && provider.tool.name.as_str() == crate::codemode::NAME
                && supported_tool_types
                    .is_some_and(|types| types.contains(&tau_proto::ToolType::Custom))
        };
        providers
            .iter()
            .copied()
            .filter(|provider| {
                let provider_supports_type = supported_tool_types
                    .is_none_or(|supported| supported.contains(&provider.tool.tool_type));
                let requires_image_content = provider
                    .tool
                    .tags
                    .iter()
                    .any(|tag| tag.as_str() == "provider-content:image");
                let provider_supports_image_content = !requires_image_content
                    || model_info.is_some_and(|info| {
                        info.input_modalities
                            .contains(&tau_proto::InputModality::Image)
                            && info
                                .tool_result_modalities
                                .contains(&tau_proto::InputModality::Image)
                    });
                let scope_available = provider.tool.provider_scope.as_ref().is_none_or(|scope| {
                    model.is_some_and(|model| {
                        &model.provider == scope
                            && self.provider_runtime.model_routes.get(model)
                                == Some(&provider.connection_id)
                    })
                });
                scope_available
                    && (provider_supports_type || raw_exec(provider))
                    && provider_supports_image_content
                    && (!provider
                        .tool
                        .tags
                        .iter()
                        .any(|tag| tag.as_str() == "provider-content:audio")
                        || (provider.tool.provider_media() == Some(tau_proto::ToolMedia::Audio)
                            && model.is_some_and(|model| self.supports_audio_results(model))))
                    && self.is_tool_enabled_for_role_model(
                        &provider.tool,
                        provider.tool_group.as_ref(),
                        role_name,
                        model,
                    )
            })
            .map(|provider| {
                if provider.kind == tau_core::ToolProviderKind::Internal
                    && provider.tool.name.as_str() == crate::codemode::NAME
                {
                    crate::codemode::exec_spec(
                        provider.tool.clone(),
                        self.codemode_selection(model).interpreter,
                        raw_exec(provider),
                        model_info.is_some_and(|info| {
                            info.tags
                                .iter()
                                .any(|tag| tag.as_str() == tau_proto::SCHEME_EXEC_GRAMMAR_TAG)
                        }),
                    )
                } else {
                    provider.tool.clone()
                }
            })
            .collect()
    }

    pub(super) fn tool_model_visible_name<'a>(
        &self,
        spec: &'a tau_proto::ToolSpec,
    ) -> &'a ToolName {
        spec.model_visible_name.as_ref().unwrap_or(&spec.name)
    }

    pub(super) fn has_registered_tool_name(&self, requested_name: &ToolName) -> bool {
        for spec in self.tool_routing.registry.all_tools() {
            if spec.name == *requested_name || self.tool_model_visible_name(spec) == requested_name
            {
                return true;
            }
        }
        false
    }

    pub(super) fn nearest_enabled_tool_name_for_role(
        &self,
        requested_name: &ToolName,
        role_name: &str,
    ) -> Option<String> {
        let names = self
            .tool_routing
            .registry
            .all_tool_providers()
            .into_iter()
            .filter(|provider| {
                !provider.tool.is_route_backing_only()
                    && self.is_tool_provider_enabled_for_role(provider, role_name)
                    && self.direct_tool(
                        self.codemode(self.config.selected_model.as_ref()),
                        &provider.tool,
                    )
                    && !self.is_model_hidden_tool(&provider.tool)
            })
            .map(|provider| self.tool_model_visible_name(&provider.tool).as_str());
        nearest_name_suggestion(requested_name.as_str(), names)
    }

    pub(super) fn nearest_enabled_tool_name_for_prompt(
        &self,
        requested_name: &ToolName,
        agent_prompt_id: &AgentPromptId,
    ) -> Option<String> {
        // Unavailable-tool diagnostics for model calls must be based on the
        // exact prompt-owned tool snapshot when one exists. The role's live
        // tool surface may have changed since the provider saw the
        // prompt; suggesting a current-role-only tool would steer the
        // model toward a tool it could not have selected in that turn.
        let specs = self
            .prompt_coordination
            .prompt_runtime
            .tool_specs
            .get(agent_prompt_id)?;
        let mode = self.prompt_codemode(agent_prompt_id);
        let names = specs
            .iter()
            .filter(|spec| self.direct_tool(mode, spec) && !self.is_model_hidden_tool(spec))
            .map(|spec| self.tool_model_visible_name(spec).as_str());
        nearest_name_suggestion(requested_name.as_str(), names)
    }

    pub(super) fn tool_call_waits_for_staged_registration(
        &self,
        cid: &AgentId,
        requested_name: &ToolName,
        agent_prompt_id: Option<&AgentPromptId>,
    ) -> bool {
        let Some((internal_name, visible_name)) =
            self.staged_wait_tool_names(cid, requested_name, agent_prompt_id)
        else {
            return false;
        };
        self.extensions.activation_staging.values().any(|stage| {
            stage.tool_registrations.iter().any(|registration| {
                registration.tool.name == internal_name
                    || self.tool_model_visible_name(&registration.tool) == &visible_name
            })
        })
    }

    pub(super) fn staged_wait_tool_names(
        &self,
        cid: &AgentId,
        requested_name: &ToolName,
        agent_prompt_id: Option<&AgentPromptId>,
    ) -> Option<(ToolName, ToolName)> {
        if let Some(agent_prompt_id) = agent_prompt_id {
            let spec =
                self.resolve_enabled_tool_spec_for_prompt(requested_name, agent_prompt_id)?;
            if !self.tool_identity_is_authorized(&spec.name, Some(cid)) {
                return None;
            }
            if self
                .tool_routing
                .registry
                .resolve_provider(&spec.name)
                .is_some()
            {
                return None;
            }
            return Some((
                spec.name.clone(),
                self.tool_model_visible_name(spec).clone(),
            ));
        }

        let role_name = self.role_name_for_agent_id(cid);
        if self
            .resolve_enabled_tool_name_for_role(requested_name, &role_name)
            .is_some()
        {
            return None;
        }
        self.extensions
            .activation_staging
            .values()
            .flat_map(|stage| stage.tool_registrations.iter())
            .find(|registration| {
                !registration.tool.is_route_backing_only()
                    && self.is_registered_tool_enabled_for_role(registration, &role_name)
                    && self.tool_identity_is_authorized(&registration.tool.name, Some(cid))
                    && (registration.tool.name == *requested_name
                        || self.tool_model_visible_name(&registration.tool) == requested_name)
            })
            .map(|registration| {
                (
                    registration.tool.name.clone(),
                    self.tool_model_visible_name(&registration.tool).clone(),
                )
            })
    }

    pub(super) fn is_tool_enabled_for_role_model(
        &self,
        spec: &tau_proto::ToolSpec,
        group: Option<&tau_proto::ToolGroup>,
        role_name: &str,
        model: Option<&ModelId>,
    ) -> bool {
        if spec.name.as_str() == crate::codemode::NAME
            && self
                .config
                .accepted_harness_settings
                .startup
                .codemode
                .reserves_exec()
            && self.codemode(model) == Codemode::Disabled
        {
            return false;
        }
        let model_tags = model
            .and_then(|model| self.provider_runtime.model_info.get(model))
            .map(|info| info.tags.as_slice())
            .unwrap_or(&[]);
        self.is_tool_enabled_for_role_with_model_tags(spec, group, role_name, model_tags)
    }

    pub(super) fn is_tool_enabled_for_role_with_model_tags(
        &self,
        spec: &tau_proto::ToolSpec,
        group: Option<&tau_proto::ToolGroup>,
        role_name: &str,
        model_tags: &[tau_proto::ModelTag],
    ) -> bool {
        // A new presentation of trace history must respect pre-existing role
        // restrictions on access to that history, as well as its own tool rule.
        if spec.name.as_str() == crate::trace_export::SUMMARY
            && !self
                .tool_routing
                .registry
                .resolve_provider(crate::trace_export::NAME)
                .is_some_and(|p| {
                    self.is_tool_enabled_for_role_with_model_tags(
                        &p.tool,
                        p.tool_group.as_ref(),
                        role_name,
                        model_tags,
                    )
                })
        {
            return false;
        }
        // Select one reader dialect even if a role explicitly grants
        // shell:read or the public name shared by both implementations.
        if spec
            .tags
            .iter()
            .any(|tag| matches!(tag.as_str(), "shell:read:text" | "shell:read:line"))
        {
            let numbered = self.shell_tool_style(model_tags) == Some(ShellToolStyle::Edit);
            if numbered
                != spec
                    .tags
                    .iter()
                    .any(|tag| tag.as_str() == "shell:read:line")
            {
                return false;
            }
        }
        let mut enabled = self.default_tool_enabled(spec, model_tags);
        let mut rules: Vec<_> = self.config.tool_policy.rules.iter().collect();
        rules.sort_by(|(left_name, left), (right_name, right)| {
            left.priority
                .cmp(&right.priority)
                .then_with(|| left_name.cmp(right_name))
        });
        for (_, rule) in rules {
            if !(!rule.enable
                || !rule.when.model_tags.iter().all(|pattern| {
                    model_tags
                        .iter()
                        .any(|model_tag| pattern.matches(model_tag))
                }))
            {
                if tags_match_any(&spec.tags, &rule.disable_tool_tags) {
                    enabled = false;
                }
                if tags_match_any(&spec.tags, &rule.enable_tool_tags) {
                    enabled = true;
                }
            }
        }

        let Some(role) = self.config.available_roles.get(role_name) else {
            return enabled;
        };
        if let Some(tools) = &role.tools {
            enabled = tools
                .iter()
                .any(|name| self.role_tool_name_matches(name, spec, model_tags, true));
        }
        if tags_match_any(&spec.tags, &role.disable_tool_tags) {
            enabled = false;
        }
        if tags_match_any(&spec.tags, &role.enable_tool_tags) {
            enabled = true;
        }
        if let Some(group) = group {
            if role
                .disable_tool_groups
                .iter()
                .any(|name| name == &group.name)
            {
                enabled = false;
            }
            if role
                .enable_tool_groups
                .iter()
                .any(|name| name == &group.name)
            {
                enabled = true;
            }
        }
        if role
            .disable_tools
            .iter()
            .any(|name| self.role_tool_name_matches(name, spec, model_tags, false))
        {
            enabled = false;
        }
        if role
            .enable_tools
            .iter()
            .any(|name| self.role_tool_name_matches(name, spec, model_tags, true))
        {
            enabled = true;
        }
        enabled
    }

    /// Matches public role configuration before falling back to an
    /// unambiguous legacy internal name.
    fn role_tool_name_matches(
        &self,
        configured_name: &ToolName,
        spec: &tau_proto::ToolSpec,
        model_tags: &[tau_proto::ModelTag],
        restrict_managed_selection: bool,
    ) -> bool {
        // A second registration can claim the former public name of
        // bash. Never let that shadow a role's shell deny, including a
        // prefixed deny. Grants still use ordinary public-name precedence.
        if !restrict_managed_selection
            && spec.name == *configured_name
            && spec
                .tags
                .iter()
                .any(|tag| tag.as_str() == "shell:exec:generic")
        {
            return true;
        }
        let configured_is_public = self
            .tool_routing
            .registry
            .all_tools()
            .iter()
            .any(|registered| self.tool_model_visible_name(registered) == configured_name)
            || self
                .extensions
                .activation_staging
                .values()
                .flat_map(|stage| stage.tool_registrations.iter())
                .any(|registration| {
                    self.tool_model_visible_name(&registration.tool) == configured_name
                });
        if !configured_is_public {
            return spec.name == *configured_name;
        }
        if self.tool_model_visible_name(spec) != configured_name {
            return false;
        }
        let public_backing_count = self
            .tool_routing
            .registry
            .all_tools()
            .iter()
            .filter(|registered| self.tool_model_visible_name(registered) == configured_name)
            .count()
            + self
                .extensions
                .activation_staging
                .values()
                .flat_map(|stage| stage.tool_registrations.iter())
                .filter(|registration| {
                    self.tool_model_visible_name(&registration.tool) == configured_name
                })
                .count();
        if !restrict_managed_selection
            || public_backing_count < 2
            || !spec.tags.iter().any(|tag| tag.as_str() == "shell:edit")
        {
            return true;
        }
        self.shell_tool_style_for_base_enablement(model_tags)
            .is_some_and(|style| {
                spec.tags.iter().any(|tag| {
                    tag.as_str()
                        == match style {
                            ShellToolStyle::Edit => "shell:edit:line",
                            ShellToolStyle::Replace => "shell:edit:replace",
                            ShellToolStyle::Codex => "shell:edit:apply_patch",
                        }
                })
            })
    }

    /// Resolves the requested shell surface before ordinary policy and role
    /// controls.
    pub(super) fn shell_tool_style(
        &self,
        model_tags: &[tau_proto::ModelTag],
    ) -> Option<ShellToolStyle> {
        if let Some(style) = self.config.tool_policy.default_shell_tool_style {
            return Some(style);
        }
        let explicit: HashSet<_> = model_tags
            .iter()
            .filter_map(|tag| match tag.as_str() {
                "shell:tool-style:codex" => Some(ShellToolStyle::Codex),
                "shell:tool-style:edit" => Some(ShellToolStyle::Edit),
                "shell:tool-style:replace" => Some(ShellToolStyle::Replace),
                _ => None,
            })
            .collect();
        match explicit.len() {
            0 => {
                if model_tags.iter().any(|tag| tag.as_str() == "shell:chatgpt") {
                    Some(ShellToolStyle::Codex)
                } else {
                    Some(ShellToolStyle::Replace)
                }
            }
            1 => explicit.iter().copied().next(),
            _ => None,
        }
    }

    /// Apply the model's shell defaults before configurable rules and role
    /// grants.
    fn default_tool_enabled(
        &self,
        spec: &tau_proto::ToolSpec,
        model_tags: &[tau_proto::ModelTag],
    ) -> bool {
        // Generic models use bash for file work. Preserve the selected
        // reader/editor dialect for explicit role and policy grants. Blob
        // transfers are not shell:*; media consumers have more specific tags.
        if !self.has_explicit_shell_style(model_tags)
            && !model_tags.iter().any(|tag| tag.as_str() == "shell:chatgpt")
            && spec.tags.iter().any(|tag| {
                matches!(
                    tag.as_str(),
                    "shell:read" | "shell:edit" | "shell:workdir" | "blob:read" | "blob:write"
                )
            })
        {
            return false;
        }
        match self.shell_tool_style_for_base_enablement(model_tags) {
            Some(ShellToolStyle::Codex)
                if spec
                    .tags
                    .iter()
                    .any(|tag| tag.as_str().starts_with("shell:")) =>
            {
                spec.tags.iter().any(|tag| {
                    matches!(
                        tag.as_str(),
                        "shell:edit:apply_patch"
                            | "shell:exec:shell_command"
                            | "shell:workdir"
                            | "shell:lock"
                    )
                })
            }
            Some(style) if spec.tags.iter().any(|tag| tag.as_str() == "shell:edit") => {
                spec.tags.iter().any(|tag| {
                    tag.as_str()
                        == match style {
                            ShellToolStyle::Edit => "shell:edit:line",
                            ShellToolStyle::Replace => "shell:edit:replace",
                            ShellToolStyle::Codex => unreachable!("handled above"),
                        }
                })
            }
            None if self.shell_tool_style(model_tags).is_none()
                && spec.tags.iter().any(|tag| tag.as_str() == "shell:edit") =>
            {
                false
            }
            _ => spec.enabled_by_default,
        }
    }

    /// Explicit style selection restores the corresponding file tools.
    fn has_explicit_shell_style(&self, model_tags: &[tau_proto::ModelTag]) -> bool {
        self.config.tool_policy.default_shell_tool_style.is_some()
            || model_tags.iter().any(|tag| {
                matches!(
                    tag.as_str(),
                    "shell:tool-style:codex" | "shell:tool-style:edit" | "shell:tool-style:replace"
                )
            })
    }

    /// Leaves legacy ChatGPT/Codex models to their existing configurable policy
    /// rule, preserving the documented escape hatch that disables that bundle.
    pub(super) fn shell_tool_style_for_base_enablement(
        &self,
        model_tags: &[tau_proto::ModelTag],
    ) -> Option<ShellToolStyle> {
        (self.has_explicit_shell_style(model_tags)
            || !model_tags.iter().any(|tag| tag.as_str() == "shell:chatgpt"))
        .then(|| self.shell_tool_style(model_tags))
        .flatten()
    }

    /// Returns a prompt error for invalid style metadata or unavailable forced
    /// Codex support.
    pub(super) fn shell_tool_style_error(&self, model: Option<&ModelId>) -> Option<String> {
        let info = model.and_then(|id| self.provider_runtime.model_info.get(id))?;
        let explicit: HashSet<_> = info
            .tags
            .iter()
            .filter_map(|tag| match tag.as_str() {
                "shell:tool-style:codex" => Some("codex"),
                "shell:tool-style:edit" => Some("edit"),
                "shell:tool-style:replace" => Some("replace"),
                _ => None,
            })
            .collect();
        if 1 < explicit.len() {
            return Some("conflicting shell tool style tags".to_owned());
        }
        (self.codex_style_is_forced(&info.tags)
            && !info
                .supported_tool_types
                .contains(&tau_proto::ToolType::Custom))
        .then_some("Codex shell tool style requires Custom tool support".to_owned())
    }

    /// Returns whether the configured style, or an unoverridden explicit model
    /// style tag, required the Custom/Text Codex surface.
    pub(super) fn codex_style_is_forced(&self, model_tags: &[tau_proto::ModelTag]) -> bool {
        match self.config.tool_policy.default_shell_tool_style {
            Some(style) => style == ShellToolStyle::Codex,
            None => model_tags
                .iter()
                .any(|tag| tag.as_str() == "shell:tool-style:codex"),
        }
    }

    pub(super) fn resolve_enabled_tool_spec_for_role(
        &self,
        requested_name: &ToolName,
        role_name: &str,
    ) -> Option<&tau_proto::ToolSpec> {
        for provider in self.tool_routing.registry.all_tool_providers() {
            let spec = &provider.tool;
            if spec.provider_scope.is_some()
                || !self.is_tool_provider_enabled_for_role(provider, role_name)
            {
                continue;
            }
            if self.tool_model_visible_name(spec) == requested_name {
                return Some(spec);
            }
        }
        None
    }

    /// Freezes scoped-selection aliases, including a chosen generic fallback.
    /// Unrelated generic-only tools retain their existing reconnect behavior.
    pub(super) fn selected_backing_connections(
        &self,
        specs: &[tau_proto::ToolSpec],
    ) -> (
        HashMap<ToolName, tau_proto::ConnectionId>,
        HashSet<ToolName>,
    ) {
        let scoped_aliases = self
            .tool_routing
            .registry
            .all_tool_providers()
            .into_iter()
            .filter(|provider| provider.tool.provider_scope.is_some())
            .map(|provider| self.tool_model_visible_name(&provider.tool).clone())
            .collect::<HashSet<_>>();
        // A replacement instance cannot inherit an earlier instance's barriers.
        let registry = &self.tool_routing.registry;
        let ordered = specs
            .iter()
            .filter(|spec| {
                spec.tags
                    .iter()
                    .any(|tag| tag.as_str() == tau_proto::RESPONSE_BARRIER_TOOL_TAG)
            })
            .filter_map(|spec| registry.resolve_provider(spec.name.as_str()))
            .map(|provider| &provider.connection_id)
            .collect::<HashSet<_>>();
        let mut connections = HashMap::new();
        let mut ordinary = HashSet::new();
        for spec in specs {
            let Some(provider) = registry.resolve_provider(spec.name.as_str()) else {
                continue;
            };
            let alias = self.tool_model_visible_name(&provider.tool);
            let scoped = scoped_aliases.contains(alias);
            // Check the declaration: projected web_search_external still
            // needs live web policy, but a literal alias of that name is
            // ordinary.
            if scoped && !matches!(alias.as_str(), "web_search" | "web_fetch") {
                ordinary.insert(spec.name.clone());
            }
            if scoped
                || ordered.contains(&provider.connection_id)
                || (self.tool_model_visible_name(spec).as_str() == "web_search_external"
                    && alias.as_str() == "web_search")
            {
                connections.insert(spec.name.clone(), provider.connection_id.clone());
            }
        }
        (connections, ordinary)
    }

    /// Resolves automatic backing selection using an agent's authoritative
    /// route.
    ///
    /// Calls lacking an exact route retain generic role lookup, but cannot gain
    /// access to a provider-scoped backing through that fallback.
    pub(super) fn resolve_enabled_tool_spec_for_agent(
        &self,
        requested_name: &ToolName,
        cid: &AgentId,
    ) -> Option<tau_proto::ToolSpec> {
        self.resolve_route_backing_for_agent(requested_name, cid)
            .filter(|spec| !spec.is_route_backing_only())
    }

    /// Include selected outbound grants without making them callable.
    pub(super) fn resolve_route_backing_for_agent(
        &self,
        requested_name: &ToolName,
        cid: &AgentId,
    ) -> Option<tau_proto::ToolSpec> {
        self.find_selected_backing(cid, requested_name, |spec| {
            self.tool_model_visible_name(spec) == requested_name
        })
    }

    /// Peer requests name the internal tool, even when web projection renamed
    /// it.
    pub(super) fn callable_backing_selected(
        &self,
        cid: &AgentId,
        alias: &ToolName,
        internal: &ToolName,
    ) -> bool {
        self.find_selected_backing(cid, alias, |spec| {
            !spec.is_route_backing_only() && &spec.name == internal
        })
        .is_some()
    }

    fn find_selected_backing(
        &self,
        cid: &AgentId,
        requested_name: &ToolName,
        matches: impl Fn(&tau_proto::ToolSpec) -> bool,
    ) -> Option<tau_proto::ToolSpec> {
        if let Some(backings) = self.selected_backings(cid) {
            return backings.into_iter().find(matches);
        }
        self.resolve_enabled_tool_spec_for_role(requested_name, &self.role_name_for_agent_id(cid))
            .filter(|spec| self.tool_identity_is_authorized(&spec.name, Some(cid)))
            .filter(|spec| matches(spec))
            .cloned()
    }

    /// Project once for a batch of lookups. Only absence of a model permits
    /// generic role lookup; a failed projection selects nothing.
    pub(super) fn selected_backings(&self, cid: &AgentId) -> Option<Vec<tau_proto::ToolSpec>> {
        let model = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| self.model_for_agent_role(agent))?;
        let Ok(mut surface) = self.prepare_prompt_surface_for_dispatch_timed(
            &self.role_name_for_agent_id(cid),
            Some(cid),
            Some(cid),
            &model,
            false,
            false,
            None,
            None,
        ) else {
            return Some(Vec::new());
        };
        surface.tool_specs.extend(surface.route_backings);
        Some(surface.tool_specs)
    }

    /// Final harness-owned veto; in-flight main candidates confer no authority.
    pub(super) fn has_canonical_main_authority(&self, cid: &AgentId) -> bool {
        self.main_agent_id() == Some(cid) && self.main_agent_is_eligible(cid)
    }

    /// Evaluate live restrictions on a registered tool, independently of
    /// prompt-local grants.
    pub(super) fn tool_identity_is_authorized(
        &self,
        name: &ToolName,
        agent_id: Option<&AgentId>,
    ) -> bool {
        if matches!(name.as_str(), "message_release" | "message_reject") {
            return agent_id.is_some_and(|id| {
                self.has_canonical_main_authority(id)
                    && self
                        .session_runtime
                        .agent_store
                        .agent(id.as_str())
                        .is_some_and(tau_core::AgentTree::has_legacy_peer_reviews)
            });
        }
        let restricted = matches!(name.as_str(), "route" | "session_connect")
            || self
                .config
                .tool_policy
                .canonical_main_only
                .iter()
                .any(|tool| {
                    tool == name
                        || (name.as_str() == crate::trace_export::SUMMARY
                            && tool.as_str() == crate::trace_export::NAME)
                });
        !restricted || agent_id.is_some_and(|id| self.has_canonical_main_authority(id))
    }

    pub(super) fn resolve_enabled_tool_spec_for_prompt(
        &self,
        requested_name: &ToolName,
        agent_prompt_id: &AgentPromptId,
    ) -> Option<&tau_proto::ToolSpec> {
        self.frozen_tool_spec_for_prompt(requested_name, agent_prompt_id)
            .filter(|spec| self.direct_tool(self.prompt_codemode(agent_prompt_id), spec))
    }

    /// Look up an authorized tool before selecting the direct or nested
    /// interface.
    pub(super) fn frozen_tool_spec_for_prompt(
        &self,
        requested_name: &ToolName,
        agent_prompt_id: &AgentPromptId,
    ) -> Option<&tau_proto::ToolSpec> {
        let specs = self
            .prompt_coordination
            .prompt_runtime
            .tool_specs
            .get(agent_prompt_id)?;
        specs
            .iter()
            .find(|spec| self.tool_model_visible_name(spec) == requested_name)
    }

    pub(super) fn resolve_enabled_tool_name_for_role(
        &self,
        requested_name: &ToolName,
        role_name: &str,
    ) -> Option<(ToolName, ToolName)> {
        self.resolve_enabled_tool_spec_for_role(requested_name, role_name)
            .filter(|spec| !spec.is_route_backing_only())
            .map(|spec| {
                (
                    spec.name.clone(),
                    self.tool_model_visible_name(spec).clone(),
                )
            })
    }

    pub(super) fn is_registered_tool_enabled_for_role(
        &self,
        registration: &ToolRegistrationDeclared,
        role_name: &str,
    ) -> bool {
        self.is_tool_enabled_for_role(
            &registration.tool,
            registration.tool_group.as_ref(),
            role_name,
        )
    }

    pub(super) fn is_tool_provider_enabled_for_role(
        &self,
        provider: &tau_core::ToolProvider,
        role_name: &str,
    ) -> bool {
        self.is_tool_enabled_for_role(&provider.tool, provider.tool_group.as_ref(), role_name)
    }

    pub(super) fn is_tool_enabled_for_role(
        &self,
        spec: &tau_proto::ToolSpec,
        group: Option<&tau_proto::ToolGroup>,
        role_name: &str,
    ) -> bool {
        self.is_tool_enabled_for_role_model(
            spec,
            group,
            role_name,
            self.config.selected_model.as_ref(),
        )
    }
}
