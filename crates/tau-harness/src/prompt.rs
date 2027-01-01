//! Building blocks for the per-turn prompt: the system prompt body, the
//! AGENTS.md context message, and the conversation assembly that turns a
//! [`tau_core::AgentTree`] into item-based prompt context.

use std::borrow::Cow;
use std::collections::hash_map::DefaultHasher as PathStdDefaultHasher;
use std::{
    cell as path_std_cell, cmp as path_std_cmp, collections as path_std_collections,
    hash as path_std_hash, time as path_std_time,
};

use handlebars::Renderable as _;
use tau_core::AgentEntry;
use tau_proto::{ContextItem, ModelId, ModelTag, PromptFragment, PromptSection, ToolName};

mod incoming_notices;
mod provider_context_projection;
pub(crate) use provider_context_projection::ProviderReplay;
pub(crate) mod provider_switch_warning;

#[cfg(test)]
thread_local! {
    static PROMPT_CONTEXT_CONSTRUCTION_COUNT: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    static PROMPT_PREFLIGHT_ENTRY_VISIT_COUNT: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    static PROMPT_TEMPLATE_PARSE_COUNT: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    static PROMPT_TEMPLATE_RENDER_COUNT: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

/// Reset test-only counters for prompt construction and preflight work.
#[cfg(test)]
pub(crate) fn reset_prompt_preflight_test_counters() {
    PROMPT_CONTEXT_CONSTRUCTION_COUNT.set(0);
    PROMPT_PREFLIGHT_ENTRY_VISIT_COUNT.set(0);
}

/// Return the test-only complete prompt-context construction count.
#[cfg(test)]
pub(crate) fn prompt_context_construction_count() -> usize {
    PROMPT_CONTEXT_CONSTRUCTION_COUNT.get()
}

/// Return the test-only canonical-entry preflight visit count.
#[cfg(test)]
pub(crate) fn prompt_preflight_entry_visit_count() -> usize {
    PROMPT_PREFLIGHT_ENTRY_VISIT_COUNT.get()
}

/// Reset deterministic template parse and render work counters.
#[cfg(test)]
pub(crate) fn reset_prompt_template_test_counters() {
    PROMPT_TEMPLATE_PARSE_COUNT.set(0);
    PROMPT_TEMPLATE_RENDER_COUNT.set(0);
}

/// Return the number of immutable template sources parsed by the current test.
#[cfg(test)]
pub(crate) fn prompt_template_parse_count() -> usize {
    PROMPT_TEMPLATE_PARSE_COUNT.get()
}

/// Return the number of dynamic template renders performed by the current test.
#[cfg(test)]
pub(crate) fn prompt_template_render_count() -> usize {
    PROMPT_TEMPLATE_RENDER_COUNT.get()
}

use crate::discovery::{DiscoveredAgentsFile, DiscoveredSkill};
pub(crate) const BUILT_IN_SYSTEM_TEMPLATE_NAME: &str = "built-in";
const BUILT_IN_SYSTEM_PREFIX: &str = include_str!("../prompts/system-prefix.hbs");
const BUILT_IN_SYSTEM_SUFFIX: &str = include_str!("../prompts/system.hbs");
const BUILT_IN_SYSTEM_PROMPT_TEMPLATE: &str = concat!(
    include_str!("../prompts/system-prefix.hbs"),
    include_str!("../prompts/system.hbs")
);
const MESSAGE_CLOSE: &str = "</message>";
const PEER_MESSAGE_CLOSE: &str = "</tau_peer_message>";
const PEER_MESSAGE_CLOSE_VISIBLE: &str = "&lt;/tau_peer_message&gt;";
const WATCH_RESPONSE_CLOSE: &str = "</response>";
const WATCH_PROMPT_CLOSE: &str = "</prompt>";

/// Reusable strict Handlebars registry and exact immutable-source parse cache.
///
/// The cache stores parsed templates only. Every invocation still renders
/// against current dynamic data, so agent context, secrets, capabilities, and
/// other per-dispatch values can never be reused as final output.
pub(crate) struct PromptTemplateEngine {
    /// Registry configured once with Tau's escaping policy and helper set.
    registry: handlebars::Handlebars<'static>,
    /// Parsed sources in collision-safe generation/content hash buckets.
    cache: path_std_cell::RefCell<PromptTemplateCache>,
}

/// Active exact source generation and its bounded parsed-template cache.
#[derive(Default)]
struct PromptTemplateCache {
    /// Monotonic process-local source generation.
    generation: u64,
    /// Exact ordered source snapshot owning this generation.
    sources: Vec<String>,
    /// Parsed sources in collision-safe generation/content hash buckets.
    templates: std::collections::HashMap<u64, Vec<CachedPromptTemplate>>,
}

/// One collision-safe immutable source cache entry.
struct CachedPromptTemplate {
    /// Generation that owns this source.
    generation: u64,
    /// Exact source bytes used to reject hash collisions.
    source: String,
    /// Parsed immutable Handlebars template.
    template: handlebars::Template,
}

impl Default for PromptTemplateEngine {
    fn default() -> Self {
        Self {
            registry: prompt_template_renderer(),
            cache: path_std_cell::RefCell::new(PromptTemplateCache::default()),
        }
    }
}

impl PromptTemplateEngine {
    /// Return the number of parsed templates retained for the active
    /// generation.
    #[cfg(test)]
    fn cached_template_count(&self) -> usize {
        self.cache.borrow().templates.values().map(Vec::len).sum()
    }

    /// Select the exact ordered source snapshot for one render generation.
    ///
    /// A changed system, ordinary-fragment, or tool-fragment source advances
    /// the generation and discards all parsed entries from the old snapshot.
    fn activate_source_snapshot(
        &self,
        system_template: &str,
        prompt_fragments: &[PromptFragment],
        tool_prompt_fragments: &[ToolPromptFragment],
        additional_templates: &[&str],
    ) -> u64 {
        let sources = std::iter::once(system_template)
            .chain(
                prompt_fragments
                    .iter()
                    .map(|fragment| fragment.template.as_str()),
            )
            .chain(
                tool_prompt_fragments
                    .iter()
                    .map(|item| item.fragment.template.as_str()),
            )
            .chain(additional_templates.iter().copied());
        let mut cache = self.cache.borrow_mut();
        let unchanged = cache.sources.len()
            == 1 + prompt_fragments.len()
                + tool_prompt_fragments.len()
                + additional_templates.len()
            && cache.sources.iter().map(String::as_str).eq(sources.clone());
        if !unchanged {
            cache.generation = cache.generation.wrapping_add(1);
            cache.sources = sources.map(str::to_owned).collect();
            cache.templates.clear();
        }
        cache.generation
    }

    /// Parse an immutable source at most once per exact generation/content key
    /// and render it against the supplied current data.
    fn render(
        &self,
        generation: u64,
        source: &str,
        data: &serde_json::Value,
    ) -> Result<String, handlebars::RenderError> {
        #[cfg(test)]
        PROMPT_TEMPLATE_RENDER_COUNT.set(PROMPT_TEMPLATE_RENDER_COUNT.get() + 1);

        let mut hasher = PathStdDefaultHasher::new();
        path_std_hash::Hash::hash(&generation, &mut hasher);
        path_std_hash::Hash::hash(source, &mut hasher);
        let key = path_std_hash::Hasher::finish(&hasher);
        let matches =
            |entry: &CachedPromptTemplate| entry.generation == generation && entry.source == source;
        if !self
            .cache
            .borrow()
            .templates
            .get(&key)
            .is_some_and(|bucket| bucket.iter().any(matches))
        {
            #[cfg(test)]
            PROMPT_TEMPLATE_PARSE_COUNT.set(PROMPT_TEMPLATE_PARSE_COUNT.get() + 1);
            let template =
                handlebars::Template::compile(source).map_err(handlebars::RenderError::from)?;
            self.cache
                .borrow_mut()
                .templates
                .entry(key)
                .or_default()
                .push(CachedPromptTemplate {
                    generation,
                    source: source.to_owned(),
                    template,
                });
        }
        let cache = self.cache.borrow();
        let template = &cache
            .templates
            .get(&key)
            .and_then(|bucket| bucket.iter().find(|entry| matches(entry)))
            .expect("parsed prompt template cache entry must exist")
            .template;
        let context = handlebars::Context::wraps(data)?;
        let mut render_context = handlebars::RenderContext::new(None);
        template.renders(&self.registry, &context, &mut render_context)
    }
}

pub(crate) fn built_in_system_prompt_templates() -> std::collections::HashMap<String, String> {
    path_std_collections::HashMap::from([(
        BUILT_IN_SYSTEM_TEMPLATE_NAME.to_owned(),
        BUILT_IN_SYSTEM_PROMPT_TEMPLATE.to_owned(),
    )])
}

/// Tool-scoped prompt fragment plus the model-visible tool name used for its
/// heading.
#[derive(Clone, Debug)]
pub(crate) struct ToolPromptFragment {
    /// Model-visible tool name used in the automatic prompt-fragment heading.
    pub(crate) tool_name: ToolName,
    /// Original tool-scoped prompt fragment template registered by the
    /// provider.
    pub(crate) fragment: PromptFragment,
}

impl ToolPromptFragment {
    /// Create a tool-scoped prompt fragment wrapper.
    #[cfg(test)]
    pub(crate) fn new(tool_name: ToolName, fragment: PromptFragment) -> Self {
        Self {
            tool_name,
            fragment,
        }
    }
}

/// Context made available to role prompt Handlebars templates.
///
/// Dynamic system-prompt values remain template inputs as required by
/// `GATE-tau-harness-system-prompt-templates`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RolePromptTemplateContext<'a> {
    /// Name of the role whose prompt is being rendered.
    pub(crate) role_name: &'a str,
    /// Stable configured role-group name containing the rendered role.
    pub(crate) role_group: &'a str,
    /// Durable agent id whose prompt is being rendered, when the render targets
    /// a concrete agent instead of a role-only preview.
    pub(crate) agent_id: Option<&'a tau_proto::AgentId>,
    /// Canonical current directory captured when the harness process started.
    ///
    /// This session-wide path remains separate from per-agent shell workdir
    /// context, which extensions publish under `agent_context`.
    pub(crate) session_cwd: Option<&'a std::path::Path>,
    /// Exact model selected for this render, if there is a model.
    model: Option<&'a ModelId>,
    /// Tags declared for the selected route, not tags from the role's default.
    model_tags: &'a [ModelTag],
    /// Optional model-visible provenance notice for selected payload envelopes.
    pub(crate) payload_envelope_provenance_notice: Option<&'a str>,
}

/// Harness-owned capabilities visible to one prompt render.
///
/// Source-of-truth and render-failure semantics are governed by
/// `SPEC-tau-harness-prompt-dispatch`.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub(crate) struct PromptCapabilities {
    /// Model-visible tools authorized for this turn.
    pub(crate) tools: PromptToolCapabilities,
    /// Configured and currently ready extensions.
    pub(crate) extensions: PromptExtensionCapabilities,
}

/// Tool capability context for one prompt render.
#[derive(Clone, Debug, serde::Serialize)]
pub(crate) struct PromptToolCapabilities {
    /// Sorted, deduplicated model-visible tool names.
    pub(crate) available: Vec<String>,
    /// Whether the selected effective provider route supports parallel calls.
    pub(crate) parallel_calls: bool,
    /// Whether code mode excludes ordinary direct tools.
    pub(crate) exec_only: bool,
    /// Whether the active exec catalog uses Scheme calls.
    pub(crate) exec_scheme: bool,
    /// Registered signatures for the effective nested tool surface.
    pub(crate) exec_catalog: String,
    /// Presentation only; custom templates can still inspect exec_catalog.
    pub(crate) exec_display: String,
    /// Interpreter-specific helper instructions when discovery is unavailable.
    pub(crate) exec_media: String,
    /// Granted nested names callable directly in the Python VM.
    pub(crate) exec_bare_tools: Vec<String>,
    /// Whether exec can report status through the hidden status tool.
    pub(crate) exec_status: bool,
    /// Whether exec can request attention independently of status.
    pub(crate) exec_attention: bool,
    /// Whether exec grants the built-in nested cancellation tool.
    pub(crate) exec_cancel: bool,
    /// Whether the built-in skill loader is in the exec catalog.
    pub(crate) exec_skill: bool,
    /// Whether exec can start a child agent.
    pub(crate) exec_agent_start: bool,
    /// Whether exec can acquire directory locks.
    pub(crate) exec_dir_lock: bool,
    /// A pinned image utility and a provider supporting both delivery paths.
    pub(crate) print_image: bool,
    /// A pinned utility and model with native and background audio support.
    pub(crate) audio: bool,
    /// Model-visible alias of a nested shell command tool, if available.
    pub(crate) exec_shell: Option<String>,
    /// Command argument for the chosen nested shell example.
    pub(crate) exec_shell_command_arg: Option<&'static str>,
    /// Whether the chosen shell alias is a Python global.
    pub(crate) exec_shell_bare: bool,
}

impl Default for PromptToolCapabilities {
    fn default() -> Self {
        Self {
            available: Vec::new(),
            parallel_calls: true,
            exec_only: false,
            exec_scheme: false,
            exec_catalog: String::new(),
            exec_display: String::new(),
            exec_media: String::new(),
            exec_bare_tools: Vec::new(),
            exec_status: false,
            exec_attention: false,
            exec_cancel: false,
            exec_skill: false,
            exec_agent_start: false,
            exec_dir_lock: false,
            print_image: false,
            audio: false,
            exec_shell: None,
            exec_shell_command_arg: None,
            exec_shell_bare: false,
        }
    }
}

/// Extension capability context for one prompt render.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub(crate) struct PromptExtensionCapabilities {
    /// Sorted, deduplicated names enabled by final startup configuration.
    pub(crate) enabled: Vec<String>,
    /// Sorted, deduplicated names whose runtime is currently ready.
    pub(crate) active: Vec<String>,
}

impl PromptCapabilities {
    /// Build deterministic capability data for a turn.
    pub(crate) fn new(
        available_tools: impl IntoIterator<Item = String>,
        enabled_extensions: impl IntoIterator<Item = String>,
        active_extensions: impl IntoIterator<Item = String>,
    ) -> Self {
        Self {
            tools: PromptToolCapabilities {
                available: sorted_unique(available_tools),
                ..Default::default()
            },
            extensions: PromptExtensionCapabilities {
                enabled: sorted_unique(enabled_extensions),
                active: sorted_unique(active_extensions),
            },
        }
    }

    /// Set the effective provider route's parallel-tool-call capability.
    pub(crate) fn with_parallel_tool_calls(mut self, supported: bool) -> Self {
        self.tools.parallel_calls = supported;
        self
    }
}

fn sorted_unique(values: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut values = values.into_iter().collect::<Vec<_>>();
    values.sort();
    values.dedup();
    values
}

impl<'a> RolePromptTemplateContext<'a> {
    /// Build template context for a role-only render.
    pub(crate) fn for_role(role_name: &'a str) -> Self {
        Self {
            role_name,
            role_group: role_name,
            agent_id: None,
            session_cwd: None,
            model: None,
            model_tags: &[],
            payload_envelope_provenance_notice: None,
        }
    }

    /// Build template context for a concrete agent prompt render.
    pub(crate) fn for_agent(role_name: &'a str, agent_id: &'a tau_proto::AgentId) -> Self {
        Self {
            role_name,
            role_group: role_name,
            agent_id: Some(agent_id),
            session_cwd: None,
            model: None,
            model_tags: &[],
            payload_envelope_provenance_notice: None,
        }
    }

    /// Supply the configured group containing this role.
    pub(crate) fn with_role_group(mut self, role_group: &'a str) -> Self {
        self.role_group = role_group;
        self
    }

    /// Supply the canonical current directory captured for this harness
    /// session.
    pub(crate) fn with_session_cwd(mut self, session_cwd: &'a std::path::Path) -> Self {
        self.session_cwd = Some(session_cwd);
        self
    }

    /// Supply the effective model and tags from its selected route.
    pub(crate) fn with_model(mut self, model: Option<&'a ModelId>, tags: &'a [ModelTag]) -> Self {
        self.model = model;
        self.model_tags = tags;
        self
    }

    /// Supply the optional model-visible payload-envelope provenance notice.
    pub(crate) fn with_payload_envelope_provenance_notice(
        mut self,
        notice: Option<&'a str>,
    ) -> Self {
        self.payload_envelope_provenance_notice = notice;
        self
    }
}

/// Builds the system prompt from Tau defaults plus role prompt and prompt
/// fragments.
///
/// Must be deterministic and stable across turns of the same session
/// — see the linear-prefix invariant in `send_prompt_to_agent`.
/// Tools and skills are sorted by name (HashMap iteration would
/// otherwise drift). The current date is intentionally omitted:
/// including it would invalidate the prompt cache every midnight
/// UTC.
#[cfg(test)]
pub(crate) fn build_system_prompt(
    skills: &std::collections::HashMap<tau_proto::SkillName, DiscoveredSkill>,
    prompt_fragments: &[PromptFragment],
) -> String {
    build_system_prompt_with_template_context(
        BUILT_IN_SYSTEM_PROMPT_TEMPLATE,
        skills,
        prompt_fragments,
        serde_json::json!({}),
        RolePromptTemplateContext::for_role(""),
    )
}

/// Builds the system prompt with role prompt sections rendered as Handlebars.
#[cfg(test)]
pub(crate) fn build_system_prompt_with_template_context(
    system_template: &str,
    skills: &std::collections::HashMap<tau_proto::SkillName, DiscoveredSkill>,
    prompt_fragments: &[PromptFragment],
    agent_context: serde_json::Value,
    template_context: RolePromptTemplateContext<'_>,
) -> String {
    build_system_prompt_with_tool_template_context(
        system_template,
        skills,
        prompt_fragments,
        &[],
        agent_context,
        template_context,
        PromptCapabilities::default(),
    )
}

/// Builds the system prompt with ordinary prompt fragments and tool-scoped
/// prompt fragments rendered into separate template sections.
#[cfg(test)]
pub(crate) fn build_system_prompt_with_tool_template_context(
    system_template: &str,
    skills: &std::collections::HashMap<tau_proto::SkillName, DiscoveredSkill>,
    prompt_fragments: &[PromptFragment],
    tool_prompt_fragments: &[ToolPromptFragment],
    agent_context: serde_json::Value,
    template_context: RolePromptTemplateContext<'_>,
    capabilities: PromptCapabilities,
) -> String {
    try_build_system_prompt_with_tool_template_context(
        system_template,
        skills,
        prompt_fragments,
        tool_prompt_fragments,
        agent_context,
        template_context,
        capabilities,
    )
    .expect("test prompt template should render")
}

/// Render a complete system prompt, returning any template error to the caller.
#[cfg(test)]
pub(crate) fn try_build_system_prompt_with_tool_template_context(
    system_template: &str,
    skills: &std::collections::HashMap<tau_proto::SkillName, DiscoveredSkill>,
    prompt_fragments: &[PromptFragment],
    tool_prompt_fragments: &[ToolPromptFragment],
    agent_context: serde_json::Value,
    template_context: RolePromptTemplateContext<'_>,
    capabilities: PromptCapabilities,
) -> Result<String, handlebars::RenderError> {
    let engine = PromptTemplateEngine::default();
    // This test-only convenience API accepts arbitrary fragment order. The
    // production harness passes its already source/name/priority-sorted slices
    // directly to `try_build_system_prompt_with_engine`.
    let mut prompt_fragments = prompt_fragments.to_vec();
    prompt_fragments.sort_by_key(|fragment| fragment.priority);
    let mut tool_prompt_fragments = tool_prompt_fragments.to_vec();
    tool_prompt_fragments.sort_by_key(|item| item.fragment.priority);
    try_build_system_prompt_with_engine(
        &engine,
        system_template,
        skills,
        &prompt_fragments,
        &tool_prompt_fragments,
        agent_context,
        template_context,
        capabilities,
    )
}

/// Render one system prompt with a reusable registry and immutable-source
/// cache.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn try_build_system_prompt_with_engine(
    engine: &PromptTemplateEngine,
    system_template: &str,
    skills: &std::collections::HashMap<tau_proto::SkillName, DiscoveredSkill>,
    prompt_fragments: &[PromptFragment],
    tool_prompt_fragments: &[ToolPromptFragment],
    agent_context: serde_json::Value,
    template_context: RolePromptTemplateContext<'_>,
    capabilities: PromptCapabilities,
) -> Result<String, handlebars::RenderError> {
    Ok(
        try_build_system_prompt_and_additional_templates_with_engine(
            engine,
            system_template,
            skills,
            prompt_fragments,
            tool_prompt_fragments,
            agent_context,
            template_context,
            capabilities,
            &[],
        )?
        .system_prompt,
    )
}

/// One system-prompt render plus templates evaluated from the same fragment
/// inputs.
#[derive(Debug)]
pub(crate) struct PromptTemplateRender {
    /// Complete rendered system prompt.
    pub(crate) system_prompt: String,
    /// Source-owned boundary between reusable instructions and the stock
    /// suffix.
    pub(crate) reusable_system_prompt_bytes: Option<usize>,
    /// Additional template results; whitespace-only output is represented as
    /// `None`, matching ordinary prompt-fragment omission.
    pub(crate) additional: Vec<Option<String>>,
}

/// Render a system prompt and additional prompt-fragment-compatible templates
/// against one exact dynamic input snapshot.
#[allow(clippy::too_many_arguments)]
pub(crate) fn try_build_system_prompt_and_additional_templates_with_engine(
    engine: &PromptTemplateEngine,
    system_template: &str,
    skills: &std::collections::HashMap<tau_proto::SkillName, DiscoveredSkill>,
    prompt_fragments: &[PromptFragment],
    tool_prompt_fragments: &[ToolPromptFragment],
    agent_context: serde_json::Value,
    template_context: RolePromptTemplateContext<'_>,
    capabilities: PromptCapabilities,
    additional_templates: &[&str],
) -> Result<PromptTemplateRender, handlebars::RenderError> {
    let template_generation = engine.activate_source_snapshot(
        system_template,
        prompt_fragments,
        tool_prompt_fragments,
        additional_templates,
    );
    let payload_envelope_provenance_notice = template_context.payload_envelope_provenance_notice;
    let mut data = prompt_template_data(template_context, skills, agent_context, capabilities);
    let additional = additional_templates
        .iter()
        .map(|template| {
            engine
                .render(template_generation, template, &data)
                .map(|rendered| (!rendered.trim().is_empty()).then_some(rendered))
        })
        .collect::<Result<Vec<_>, _>>()?;
    add_fragment_template_data(
        engine,
        template_generation,
        prompt_fragments,
        tool_prompt_fragments,
        payload_envelope_provenance_notice,
        &mut data,
    )?;
    let (system_prompt, reusable_system_prompt_bytes) =
        if system_template == BUILT_IN_SYSTEM_PROMPT_TEMPLATE {
            // Never infer this split by matching headings or fragment text in
            // the rendered output.
            let mut text = engine.render(template_generation, BUILT_IN_SYSTEM_PREFIX, &data)?;
            let boundary = text.len();
            text.push_str(&engine.render(template_generation, BUILT_IN_SYSTEM_SUFFIX, &data)?);
            (text, Some(boundary))
        } else {
            (
                engine.render(template_generation, system_template, &data)?,
                None,
            )
        };
    Ok(PromptTemplateRender {
        system_prompt,
        reusable_system_prompt_bytes,
        additional,
    })
}

fn prompt_template_data(
    context: RolePromptTemplateContext<'_>,
    _skills: &std::collections::HashMap<tau_proto::SkillName, DiscoveredSkill>,
    mut agent_context: serde_json::Value,
    capabilities: PromptCapabilities,
) -> serde_json::Value {
    if let Some(object) = agent_context.as_object_mut() {
        // The built-in shell fragment intentionally renders before discovery
        // has published cwd context. Preserve that documented optional context
        // as an empty list while keeping all other missing paths strict.
        object
            .entry("cwd")
            .or_insert_with(|| serde_json::Value::Array(Vec::new()));
    }
    serde_json::json!({
        "role": {
            "name": context.role_name,
            "group": context.role_group,
        },
        "session": {
            "cwd": context.session_cwd.map(|path| path.display().to_string()),
        },
        "model": {
            "present": context.model.is_some(),
            "provider": context.model.map_or("", |model| model.provider.as_str()),
            "name": context.model.map_or("", |model| model.model.as_str()),
            "tags": context.model_tags,
        },
        "agent_id": context.agent_id.map(ToString::to_string),
        "skills": [],
        "agent_context": agent_context,
        "capabilities": capabilities,
    })
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn system_prompt_template_data(
    engine: &PromptTemplateEngine,
    template_generation: u64,
    context: RolePromptTemplateContext<'_>,
    skills: &std::collections::HashMap<tau_proto::SkillName, DiscoveredSkill>,
    prompt_fragments: &[PromptFragment],
    tool_prompt_fragments: &[ToolPromptFragment],
    agent_context: serde_json::Value,
    capabilities: PromptCapabilities,
) -> Result<serde_json::Value, handlebars::RenderError> {
    let payload_envelope_provenance_notice = context.payload_envelope_provenance_notice;
    let mut data = prompt_template_data(context, skills, agent_context, capabilities);
    add_fragment_template_data(
        engine,
        template_generation,
        prompt_fragments,
        tool_prompt_fragments,
        payload_envelope_provenance_notice,
        &mut data,
    )?;
    Ok(data)
}

/// Keep the two source-specific custom-template lists and provide one merged,
/// section-ordered view for the stock layout. Render each fragment only once.
fn add_fragment_template_data(
    engine: &PromptTemplateEngine,
    generation: u64,
    fragments: &[PromptFragment],
    tool_fragments: &[ToolPromptFragment],
    notice: Option<&str>,
    data: &mut serde_json::Value,
) -> Result<(), handlebars::RenderError> {
    let mut ordinary = Vec::new();
    let mut tools = Vec::new();
    let mut sections = path_std_collections::BTreeMap::from([
        (PromptSection::Harness, Vec::new()),
        (PromptSection::Tools, Vec::new()),
        (PromptSection::Role, Vec::new()),
        (PromptSection::Skill, Vec::new()),
        (PromptSection::Epilogue, Vec::new()),
    ]);
    for (fragment, tool) in fragments.iter().map(|f| (f, None)).chain(
        tool_fragments
            .iter()
            .map(|f| (&f.fragment, Some(&f.tool_name))),
    ) {
        if fragment.template.is_empty() {
            continue;
        }
        let rendered = engine.render(generation, fragment.template.as_str(), data)?;
        if rendered.trim().is_empty() {
            continue;
        }
        let section = fragment.section.unwrap_or(if tool.is_some() {
            PromptSection::Tools
        } else {
            PromptSection::Epilogue
        });
        let mut item = serde_json::json!({
            "name": fragment.name, "section": section, "priority": fragment.priority,
            "early": fragment.priority.get() < 100,
            "content": if tool.is_some() { rendered.trim() } else { &rendered },
        });
        if let Some(tool) = tool {
            item["tool_name"] = serde_json::json!(tool);
            tools.push(item.clone());
        } else {
            // Legacy custom-template metadata, independent of stock placement.
            item["harness"] = serde_json::json!(matches!(
                fragment.name.as_str(),
                "agent.web-tools" | "agent.available-roles" | "shell.workdir"
            ));
            ordinary.push(item.clone());
        }
        sections
            .entry(section)
            .or_default()
            .push((fragment.priority, item));
    }
    let sections = sections
        .into_iter()
        .map(|(section, mut entries)| {
            // Stable ties retain source/name order in each input, ordinary
            // before tool.
            entries.sort_by_key(|(priority, _)| *priority);
            (
                section,
                entries
                    .into_iter()
                    .map(|(_, item)| item)
                    .collect::<Vec<_>>(),
            )
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    data["prompt_sections"] = serde_json::json!(sections);
    data["prompt_fragments"] = ordinary.into();
    data["tool_prompt_fragments"] = tools.into();
    data["payload_envelope_provenance_notice"] = serde_json::json!(notice);
    Ok(())
}

fn prompt_template_renderer() -> handlebars::Handlebars<'static> {
    let mut handlebars = handlebars::Handlebars::new();
    handlebars.set_strict_mode(true);
    handlebars
        .register_partial("tau_fragment", include_str!("../prompts/fragment.hbs"))
        .expect("valid stock fragment partial");
    handlebars.register_escape_fn(handlebars::no_escape);
    handlebars.register_helper("sort", Box::new(SortHelper));
    handlebars.register_helper("eq", Box::new(EqHelper));
    handlebars.register_helper("starts_with", Box::new(StartsWithHelper));
    handlebars.register_helper("array_contains", Box::new(ArrayContainsHelper));
    handlebars.register_helper("regex_match", Box::new(RegexMatchHelper));
    handlebars.register_helper("trim", Box::new(TrimHelper));
    handlebars.register_helper("xml_escape_lax", Box::new(XmlEscapeLaxHelper));
    handlebars.register_helper("xml_escape", Box::new(XmlEscapeHelper));
    handlebars.register_helper(
        "tool_available",
        Box::new(CapabilityMembershipHelper::tool()),
    );
    handlebars.register_helper(
        "extension_enabled",
        Box::new(CapabilityMembershipHelper::extension("enabled")),
    );
    handlebars.register_helper(
        "extension_active",
        Box::new(CapabilityMembershipHelper::extension("active")),
    );
    handlebars
}

handlebars::handlebars_helper!(ArrayContainsHelper: |values: array, value: Json| values.contains(value));

struct RegexMatchHelper;

impl handlebars::HelperDef for RegexMatchHelper {
    fn call_inner<'reg: 'rc, 'rc>(
        &self,
        helper: &handlebars::Helper<'rc>,
        _: &'reg handlebars::Handlebars<'reg>,
        _: &'rc handlebars::Context,
        _: &mut handlebars::RenderContext<'reg, 'rc>,
    ) -> Result<handlebars::ScopedJson<'rc>, handlebars::RenderError> {
        let [value, pattern] = helper.params().as_slice() else {
            return Err(handlebars::RenderErrorReason::Other(
                "regex_match requires exactly two string arguments".to_owned(),
            )
            .into());
        };
        let (Some(value), Some(pattern)) = (value.value().as_str(), pattern.value().as_str())
        else {
            return Err(handlebars::RenderErrorReason::Other(
                "regex_match requires exactly two string arguments".to_owned(),
            )
            .into());
        };
        let regex = regex::Regex::new(pattern).map_err(|error| {
            handlebars::RenderErrorReason::Other(format!("invalid regex_match pattern: {error}"))
        })?;
        Ok(serde_json::Value::Bool(regex.is_match(value)).into())
    }
}

struct CapabilityMembershipHelper {
    field: &'static str,
    tool_name: bool,
}

impl CapabilityMembershipHelper {
    const fn tool() -> Self {
        Self {
            field: "available",
            tool_name: true,
        }
    }

    const fn extension(field: &'static str) -> Self {
        Self {
            field,
            tool_name: false,
        }
    }
}

impl handlebars::HelperDef for CapabilityMembershipHelper {
    fn call_inner<'reg: 'rc, 'rc>(
        &self,
        h: &handlebars::Helper<'rc>,
        _: &'reg handlebars::Handlebars<'reg>,
        _: &'rc handlebars::Context,
        _: &mut handlebars::RenderContext<'reg, 'rc>,
    ) -> Result<handlebars::ScopedJson<'rc>, handlebars::RenderError> {
        if h.params().len() != 2 {
            return Err(handlebars::RenderErrorReason::Other(
                "capability helper requires exactly two arguments".to_owned(),
            )
            .into());
        }
        let capabilities = h.param(0).expect("arity checked").value();
        let name = h
            .param(1)
            .expect("arity checked")
            .value()
            .as_str()
            .ok_or_else(|| {
                handlebars::RenderError::from(handlebars::RenderErrorReason::Other(
                    "capability name must be a string".to_owned(),
                ))
            })?;
        if self.tool_name {
            ToolName::try_new(name).ok_or_else(|| {
                handlebars::RenderError::from(handlebars::RenderErrorReason::Other(
                    "invalid tool capability name".to_owned(),
                ))
            })?;
        } else {
            tau_config::settings::validate_extension_name(name).map_err(|error| {
                handlebars::RenderError::from(handlebars::RenderErrorReason::Other(format!(
                    "invalid extension capability name: {error}"
                )))
            })?;
        }
        let values = capabilities
            .as_object()
            .and_then(|object| object.get(self.field))
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| {
                handlebars::RenderError::from(handlebars::RenderErrorReason::Other(format!(
                    "capability object must contain an array field `{}`",
                    self.field
                )))
            })?;
        if !values.iter().all(serde_json::Value::is_string) {
            return Err(handlebars::RenderErrorReason::Other(format!(
                "capability field `{}` must contain only strings",
                self.field
            ))
            .into());
        }
        Ok(handlebars::ScopedJson::Derived(serde_json::Value::Bool(
            values.iter().any(|value| value.as_str() == Some(name)),
        )))
    }
}

struct EqHelper;

impl handlebars::HelperDef for EqHelper {
    fn call_inner<'reg: 'rc, 'rc>(
        &self,
        h: &handlebars::Helper<'rc>,
        _: &'reg handlebars::Handlebars<'reg>,
        _: &'rc handlebars::Context,
        _: &mut handlebars::RenderContext<'reg, 'rc>,
    ) -> Result<handlebars::ScopedJson<'rc>, handlebars::RenderError> {
        use handlebars::JsonRender;

        let Some(left) = h.param(0) else {
            return Ok(handlebars::ScopedJson::Derived(serde_json::Value::Bool(
                false,
            )));
        };
        let Some(right) = h.param(1) else {
            return Ok(handlebars::ScopedJson::Derived(serde_json::Value::Bool(
                false,
            )));
        };
        let equal = if left.value().is_string() || right.value().is_string() {
            left.value().render() == right.value().render()
        } else {
            left.value() == right.value()
        };
        Ok(handlebars::ScopedJson::Derived(serde_json::Value::Bool(
            equal,
        )))
    }
}

struct StartsWithHelper;

impl handlebars::HelperDef for StartsWithHelper {
    fn call_inner<'reg: 'rc, 'rc>(
        &self,
        h: &handlebars::Helper<'rc>,
        _: &'reg handlebars::Handlebars<'reg>,
        _: &'rc handlebars::Context,
        _: &mut handlebars::RenderContext<'reg, 'rc>,
    ) -> Result<handlebars::ScopedJson<'rc>, handlebars::RenderError> {
        use handlebars::JsonRender;

        let Some(value) = h.param(0) else {
            return Ok(handlebars::ScopedJson::Derived(serde_json::Value::Bool(
                false,
            )));
        };
        let Some(prefix) = h.param(1) else {
            return Ok(handlebars::ScopedJson::Derived(serde_json::Value::Bool(
                false,
            )));
        };
        Ok(handlebars::ScopedJson::Derived(serde_json::Value::Bool(
            value.value().render().starts_with(&prefix.value().render()),
        )))
    }
}

struct TrimHelper;

impl handlebars::HelperDef for TrimHelper {
    fn call_inner<'reg: 'rc, 'rc>(
        &self,
        h: &handlebars::Helper<'rc>,
        _: &'reg handlebars::Handlebars<'reg>,
        _: &'rc handlebars::Context,
        _: &mut handlebars::RenderContext<'reg, 'rc>,
    ) -> Result<handlebars::ScopedJson<'rc>, handlebars::RenderError> {
        use handlebars::JsonRender;

        let Some(value) = h.param(0) else {
            return Ok(handlebars::ScopedJson::Derived(serde_json::Value::String(
                String::new(),
            )));
        };
        Ok(handlebars::ScopedJson::Derived(serde_json::Value::String(
            value.value().render().trim().to_owned(),
        )))
    }
}

/// Render template content with lax XML closing-tag escaping.
///
/// The helper replaces each literal `</` with `&lt;/` and preserves every other
/// byte. It deliberately does not parse XML: escaping every possible
/// closing-tag prefix prevents trusted wrapper confusion without escaping
/// ordinary text.
struct XmlEscapeLaxHelper;

impl handlebars::HelperDef for XmlEscapeLaxHelper {
    fn call_inner<'reg: 'rc, 'rc>(
        &self,
        h: &handlebars::Helper<'rc>,
        _: &'reg handlebars::Handlebars<'reg>,
        _: &'rc handlebars::Context,
        _: &mut handlebars::RenderContext<'reg, 'rc>,
    ) -> Result<handlebars::ScopedJson<'rc>, handlebars::RenderError> {
        use handlebars::JsonRender;

        let Some(value) = h.param(0) else {
            return Ok(handlebars::ScopedJson::Derived(serde_json::Value::String(
                String::new(),
            )));
        };
        Ok(handlebars::ScopedJson::Derived(serde_json::Value::String(
            xml_escape_lax(&value.value().render()),
        )))
    }
}

/// Escape only possible XML closing-tag prefixes in model-visible text.
fn xml_escape_lax(text: &str) -> String {
    text.replace("</", "&lt;/")
}

/// Render template content with full XML escaping for attribute-safe custom
/// templates.
struct XmlEscapeHelper;

impl handlebars::HelperDef for XmlEscapeHelper {
    fn call_inner<'reg: 'rc, 'rc>(
        &self,
        h: &handlebars::Helper<'rc>,
        _: &'reg handlebars::Handlebars<'reg>,
        _: &'rc handlebars::Context,
        _: &mut handlebars::RenderContext<'reg, 'rc>,
    ) -> Result<handlebars::ScopedJson<'rc>, handlebars::RenderError> {
        use handlebars::JsonRender;

        let Some(value) = h.param(0) else {
            return Ok(handlebars::ScopedJson::Derived(serde_json::Value::String(
                String::new(),
            )));
        };
        Ok(handlebars::ScopedJson::Derived(serde_json::Value::String(
            xml_escape(&value.value().render()),
        )))
    }
}

fn xml_escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

/// Render a non-initial work-status transition while escaping the
/// model-authored title as untrusted visible metadata.
pub(crate) fn watch_work_status_text(
    sender_label: &str,
    status: &tau_proto::AgentWatchWorkStatusNotification,
) -> Option<String> {
    let state = visible_watch_work_status_label(status)?;
    let title = status.work_status.title().unwrap_or_default().to_owned();
    Some(tau_proto::SemanticEnvelope::AgentUpdate.render_fields(
        &[
            ("agent", sender_label.to_owned()),
            ("status", state.to_owned()),
            ("task", title),
        ],
        "",
    ))
}

fn visible_watch_work_status_label(
    status: &tau_proto::AgentWatchWorkStatusNotification,
) -> Option<&'static str> {
    if status.initial {
        return None;
    }
    Some(match status.work_status.phase() {
        tau_proto::AgentWorkStatusPhase::Unreported => return None,
        tau_proto::AgentWorkStatusPhase::Working => "working",
        tau_proto::AgentWorkStatusPhase::Done => "done",
        tau_proto::AgentWorkStatusPhase::Blocked => "blocked",
        tau_proto::AgentWorkStatusPhase::Waiting => "waiting",
        tau_proto::AgentWorkStatusPhase::Unknown => "unknown",
    })
}

/// Render only closed structured provider categories; no provider-authored text
/// crosses the watch boundary.
pub(crate) fn watch_provider_status_text(
    sender_label: &str,
    status: &tau_proto::AgentWatchProviderStatusNotification,
) -> String {
    let mut headers = vec![("agent", sender_label.to_owned())];
    match status.state {
        tau_proto::AgentWatchProviderState::Retrying {
            category,
            attempt,
            next_retry_delay_secs,
        } => {
            headers.extend([
                ("status", "retrying".to_owned()),
                ("category", category.as_str().to_owned()),
                ("attempt", attempt.to_string()),
                ("next_retry_delay_secs", next_retry_delay_secs.to_string()),
            ]);
        }
        tau_proto::AgentWatchProviderState::RecoveringContext { .. } => {
            headers.extend([
                ("status", "recovering_context".to_owned()),
                ("category", "context_window".to_owned()),
            ]);
        }
        tau_proto::AgentWatchProviderState::Blocked { category } => {
            headers.extend([
                ("status", "blocked".to_owned()),
                ("category", category.as_str().to_owned()),
            ]);
        }
        tau_proto::AgentWatchProviderState::DispatchUncertain { category } => {
            headers.extend([
                ("status", "dispatch_uncertain".to_owned()),
                ("category", category.as_str().to_owned()),
            ]);
        }
        tau_proto::AgentWatchProviderState::TerminalError { failure_kind, .. } => {
            headers.extend([
                ("status", "terminal_error".to_owned()),
                ("category", failure_kind.as_str().to_owned()),
            ]);
        }
        tau_proto::AgentWatchProviderState::TerminalIncomplete { category, .. } => {
            headers.extend([
                ("status", "terminal_incomplete".to_owned()),
                ("category", category.as_str().to_owned()),
            ]);
        }
    }
    tau_proto::SemanticEnvelope::AgentUpdate.render_fields(&headers, "")
}

/// Render a concise provider snapshot for an `agent_watch` tool result.
pub(crate) fn watch_provider_status_summary(state: &tau_proto::AgentWatchProviderState) -> String {
    match state {
        tau_proto::AgentWatchProviderState::Retrying {
            category,
            attempt,
            next_retry_delay_secs,
        } => {
            let delay =
                tau_proto::format_approximate_duration_secs(u64::from(*next_retry_delay_secs));
            format!(
                "retrying ({}, attempt {attempt}, next retry about {delay})",
                category.as_str()
            )
        }
        tau_proto::AgentWatchProviderState::RecoveringContext { .. } => {
            "recovering context".to_owned()
        }
        tau_proto::AgentWatchProviderState::Blocked { category } => {
            format!("blocked ({})", category.as_str())
        }
        tau_proto::AgentWatchProviderState::DispatchUncertain { category } => {
            format!("dispatch uncertain ({})", category.as_str())
        }
        tau_proto::AgentWatchProviderState::TerminalError { failure_kind, .. } => {
            format!(
                "provider operation ended with an error ({}); this does not establish that the agent stopped",
                failure_kind.as_str()
            )
        }
        tau_proto::AgentWatchProviderState::TerminalIncomplete { category, .. } => {
            format!("terminal incomplete ({})", category.as_str())
        }
    }
}

struct SortHelper;

impl handlebars::HelperDef for SortHelper {
    fn call_inner<'reg: 'rc, 'rc>(
        &self,
        h: &handlebars::Helper<'rc>,
        _: &'reg handlebars::Handlebars<'reg>,
        _: &'rc handlebars::Context,
        _: &mut handlebars::RenderContext<'reg, 'rc>,
    ) -> Result<handlebars::ScopedJson<'rc>, handlebars::RenderError> {
        let Some(values) = h.param(0).and_then(|param| param.value().as_array()) else {
            return Ok(handlebars::ScopedJson::Derived(serde_json::Value::Array(
                Vec::new(),
            )));
        };
        let key = h.hash_get("by").and_then(|param| param.value().as_str());
        let mut sorted = values.clone();
        sorted.sort_by(|a, b| compare_template_values(a, b, key));
        Ok(handlebars::ScopedJson::Derived(serde_json::Value::Array(
            sorted,
        )))
    }
}

fn compare_template_values(
    a: &serde_json::Value,
    b: &serde_json::Value,
    key: Option<&str>,
) -> std::cmp::Ordering {
    let a = key.and_then(|key| a.get(key)).unwrap_or(a);
    let b = key.and_then(|key| b.get(key)).unwrap_or(b);
    match (a, b) {
        (serde_json::Value::Number(a), serde_json::Value::Number(b)) => a
            .as_f64()
            .partial_cmp(&b.as_f64())
            .unwrap_or(path_std_cmp::Ordering::Equal),
        (serde_json::Value::String(a), serde_json::Value::String(b)) => a.cmp(b),
        (serde_json::Value::Bool(a), serde_json::Value::Bool(b)) => a.cmp(b),
        _ => value_type_rank(a)
            .cmp(&value_type_rank(b))
            .then_with(|| a.to_string().cmp(&b.to_string())),
    }
}

fn value_type_rank(value: &serde_json::Value) -> u8 {
    match value {
        serde_json::Value::Null => 0,
        serde_json::Value::Bool(_) => 1,
        serde_json::Value::Number(_) => 2,
        serde_json::Value::String(_) => 3,
        serde_json::Value::Array(_) => 4,
        serde_json::Value::Object(_) => 5,
    }
}

/// Sample exactly the advertisements and instruction bodies delivered to a
/// model.
pub(crate) fn discovery_context_items(
    skills: &[tau_proto::DiscoveryEffectiveSkill],
    files: &[DiscoveredAgentsFile],
) -> Vec<tau_proto::DiscoveryContextItem> {
    let mut items = skills
        .iter()
        .filter(|skill| skill.add_to_prompt && !skill.disable_model_invocation)
        .map(|skill| {
            (
                format!("skill:{}", skill.name),
                None,
                tau_skills::truncate_description(&skill.description).to_string(),
                match skill.source {
                    tau_proto::DiscoveryEffectiveSkillSource::BuiltIn => {
                        tau_proto::ContextAuthority::System
                    }
                    tau_proto::DiscoveryEffectiveSkillSource::File { scope, .. } => {
                        scope.authority()
                    }
                },
            )
        })
        .collect::<Vec<_>>();
    items.sort_by(|a, b| a.0.cmp(&b.0));
    items.extend(files.iter().map(|file| {
        (
            format!("agents:{}", file.file_path.display()),
            file.applies_to.as_ref().map(|p| p.display().to_string()),
            tau_skills::parse_context_frontmatter(&file.content)
                .body
                .to_owned(),
            file.scope.authority(),
        )
    }));
    items
        .into_iter()
        .map(
            |(identity, applies_to, content, authority)| tau_proto::DiscoveryContextItem {
                identity,
                version: blake3::hash(
                    &if let Some(dir) = &applies_to {
                        serde_json::to_vec(&(authority, &content, dir))
                    } else {
                        serde_json::to_vec(&(authority, &content))
                    }
                    .expect("discovery content serializes"),
                )
                .to_hex()
                .to_string(),
                applies_to,
                content,
                authority,
            },
        )
        .collect()
}

pub(crate) fn render_effective_prompt_message(
    system_prompt: &str,
    discovery_context: Option<&tau_proto::DiscoveryContextDelivery>,
) -> String {
    let mut text = String::new();
    text.push_str("<message role=\"system\">\n");
    text.push_str(system_prompt);
    if !system_prompt.ends_with('\n') {
        text.push('\n');
    }
    text.push_str("</message>\n");

    if let Some(discovery_context) = discovery_context {
        for (authority, envelope) in discovery_context.classified_envelopes() {
            let role = match authority {
                tau_proto::ContextAuthority::System => "system",
                tau_proto::ContextAuthority::User => "user",
                tau_proto::ContextAuthority::ToolData => "tool_data",
            };
            text.push_str("\n<message role=\"");
            text.push_str(role);
            text.push_str("\" source=\"discovery\">\n");
            text.push_str(&envelope);
            if !envelope.ends_with('\n') {
                text.push('\n');
            }
            text.push_str("</message>\n");
        }
    }

    text
}

/// Returns the current date as YYYY-MM-DD without chrono.
pub(crate) fn chrono_free_date() -> String {
    // Use UNIX timestamp to derive date.
    let secs = path_std_time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = secs / 86400;
    // Simple days-since-epoch to Y-M-D (good enough, no leap second edge
    // cases).
    let mut y = 1970_i64;
    let mut remaining = days as i64;
    loop {
        let days_in_year = if y % 4 == 0 && (y % 100 != 0 || y % 400 == 0) {
            366
        } else {
            365
        };
        if remaining < days_in_year {
            break;
        }
        remaining -= days_in_year;
        y += 1;
    }
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let month_days = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    let mut m = 0;
    for md in &month_days {
        if remaining < *md {
            break;
        }
        remaining -= md;
        m += 1;
    }
    format!("{y}-{:02}-{:02}", m + 1, remaining + 1)
}

/// Converts the branch ending at `head` into LLM prompt context
/// items. Each conversation tracks its own head; with multiple
/// side agents interleaving tree mutations (one delegate's
/// teardown snapping `tree.head` to the default conv, another
/// delegate's tool result arriving moments later), `tree.head()` is
/// not reliable as the prompt-assembly cursor — use the conv's own
/// head instead.
pub(crate) struct AssembledPromptContext {
    /// Provider context with prompt-local presentation facts applied.
    pub(crate) context: tau_proto::PromptContext,
    /// Whether selected context projects a payload envelope that needs the
    /// model-visible provenance notice.
    pub(crate) contains_payload_envelope_provenance_projection: bool,
}

fn is_payload_envelope_provenance_projection(text: &str) -> bool {
    tau_proto::registered_payload_envelopes()
        .iter()
        .filter(|family| {
            family.name != tau_proto::TAU_INTERNAL_PAYLOAD_ENVELOPE.name
                && family.name != tau_proto::TAU_BACKGROUND_RESULT_PAYLOAD_ENVELOPE.name
                // Recaps always retain their typed origin, even after framing.
                && family.name != tau_proto::COMPACTION_RECAP_PAYLOAD_ENVELOPE.name
        })
        .any(|family| family.matches_whole(text))
        // Historical materialized compaction/native-replay bytes remain
        // untouched, but their old fieldless user framing still requests the
        // family notice. This recognition never selects or reprojects source.
        || (text.starts_with("<user>")
            && text.ends_with(tau_proto::USER_PAYLOAD_ENVELOPE.exact_close)
            && text
                .strip_prefix("<user>")
                .and_then(|body| {
                    body.strip_suffix(tau_proto::USER_PAYLOAD_ENVELOPE.exact_close)
                })
                .is_some_and(|body| {
                    !body.contains(tau_proto::USER_PAYLOAD_ENVELOPE.exact_close)
                }))
        || [
            ("<message>", MESSAGE_CLOSE),
            ("<tau_peer_message", PEER_MESSAGE_CLOSE),
            ("<response>", WATCH_RESPONSE_CLOSE),
            ("<prompt>", WATCH_PROMPT_CLOSE),
        ]
        .into_iter()
        .any(|(open, close)| text.ends_with(close) && text.starts_with(open))
}

fn context_items_contain_payload_envelope_provenance_projection(items: &[ContextItem]) -> bool {
    items.iter().any(|item| match item {
        ContextItem::Message(message) => message.content.iter().any(|part| match part {
            tau_proto::ContentPart::SyntheticCompactionSummary { .. } => true,
            tau_proto::ContentPart::Text { text }
            | tau_proto::ContentPart::HarnessInternalText { text, .. } => {
                is_payload_envelope_provenance_projection(text)
            }
            tau_proto::ContentPart::UrlCitation { .. }
            | tau_proto::ContentPart::CitationMetadataInvalid => false,
        }),
        ContextItem::ToolResult(result) => {
            result.presentation == tau_proto::ToolResultPresentation::HarnessDedupPointer
                || is_payload_envelope_provenance_projection(&result.output.body)
        }
        _ => false,
    })
}

#[cfg(test)]
pub(crate) fn context_block_contains_payload_envelope_provenance_projection(
    block: &tau_proto::ContextBlock,
) -> bool {
    match block {
        tau_proto::ContextBlock::UserInput(input) => {
            context_items_contain_payload_envelope_provenance_projection(&input.items)
        }
        tau_proto::ContextBlock::AssistantResponse(_) | tau_proto::ContextBlock::ToolResults(_) => {
            false
        }
    }
}

pub(crate) fn tool_results_contain_payload_envelope_provenance_projection(
    items: &[tau_proto::ToolResultItem],
) -> bool {
    items.iter().any(|item| {
        item.presentation == tau_proto::ToolResultPresentation::HarnessDedupPointer
            || is_payload_envelope_provenance_projection(&item.output.body)
    })
}

/// Returns whether the selected provider window needs the model-visible
/// exact-envelope provenance notice without materializing provider context.
pub(crate) fn active_prompt_context_contains_payload_envelope_provenance_projection(
    tree: &tau_core::AgentTree,
    head: Option<tau_core::NodeId>,
) -> bool {
    let active_window = tree.active_provider_window(head);
    let mut contains_projection = active_window
        .replacement
        .is_some_and(context_items_contain_payload_envelope_provenance_projection);

    for (node_id, entry) in active_window.transcript {
        #[cfg(test)]
        PROMPT_PREFLIGHT_ENTRY_VISIT_COUNT
            .set(PROMPT_PREFLIGHT_ENTRY_VISIT_COUNT.get().saturating_add(1));
        match entry {
            AgentEntry::Compaction {
                replacement_window, ..
            } => {
                contains_projection = context_items_contain_payload_envelope_provenance_projection(
                    replacement_window,
                );
            }
            AgentEntry::UserInput {
                items,
                submission_source,
                ..
            } => {
                contains_projection |= tree.node_has_discovery_context(node_id)
                    || tree.node_has_background_completion_prompt_provenance(node_id)
                        && is_canonical_background_completion_prompt(
                            items,
                            submission_source.as_ref(),
                        )
                    || matches!(
                        submission_source,
                        Some(
                            tau_proto::PromptSubmissionSource::HumanUi
                                | tau_proto::PromptSubmissionSource::DelegatedTask
                        )
                    )
                    || items.iter().any(|item| {
                        matches!(
                            item,
                            ContextItem::Message(message)
                                if message.content.iter().any(|part| matches!(
                                    part,
                                    tau_proto::ContentPart::HarnessInternalText { .. }
                                ))
                        )
                    });
            }
            AgentEntry::ToolResults { items } => {
                contains_projection |= items.packed_provenance_notice().unwrap_or_else(|| {
                    tool_results_contain_payload_envelope_provenance_projection(items.as_slice())
                });
            }
            AgentEntry::AgentMessage { .. } => {
                contains_projection |= agent_message_is_provider_visible(entry);
            }
            AgentEntry::MessageFact { .. } => contains_projection = true,
            AgentEntry::AssistantResponse { .. } | AgentEntry::CompactionTrigger { .. } => {}
        }
    }

    contains_projection
}

/// Assembles provider context from the selected transcript branch.
#[cfg(test)]
pub(crate) fn assemble_prompt_context_from(
    tree: &tau_core::AgentTree,
    head: Option<tau_core::NodeId>,
) -> AssembledPromptContext {
    assemble_prompt_context_window(tree, head, None, None)
}

/// Projects retained history for one destination without changing canonical
/// items. Incompatible opaque compaction fails before any provider dispatch.
pub(crate) fn assemble_prompt_context_for_provider(
    tree: &tau_core::AgentTree,
    head: Option<tau_core::NodeId>,
    prefix_through: Option<tau_proto::AgentHead>,
    destination: &tau_proto::ProviderName,
    additional_compatible_sources: &path_std_collections::HashSet<tau_proto::ModelId>,
) -> Result<(AssembledPromptContext, ProviderReplay), &'static str> {
    if prefix_through.is_some_and(|cut| !prompt_context_cut_exists(tree, head, cut)) {
        return Err(
            "Cannot materialize provider context: compaction cut is outside the retained window.",
        );
    }
    let mut projection = provider_context_projection::ProviderContextProjection {
        destination,
        additional_compatible_sources,
        replay: Default::default(),
        incompatible_compaction: false,
    };
    let context = assemble_prompt_context_window(tree, head, prefix_through, Some(&mut projection));
    if projection.incompatible_compaction {
        return Err(
            "Cannot switch provider: retained opaque compaction belongs to an incompatible or unknown provider. Continue with its original provider or start a new conversation with an explicit handoff.",
        );
    }
    Ok((context, projection.replay))
}

/// Returns whether one durable agent-message entry contributes model-visible
/// input when prompt assembly lowers the active provider window.
pub(crate) fn agent_message_is_provider_visible(entry: &AgentEntry) -> bool {
    let AgentEntry::AgentMessage {
        direction,
        kind,
        watch_provider_status,
        watch_work_status,
        watch_long_wait,
        watch_lifecycle,
        ..
    } = entry
    else {
        return false;
    };
    if *direction != tau_core::AgentMessageDirection::Inbound {
        return false;
    }
    match kind {
        tau_proto::AgentMessageKind::Message
        | tau_proto::AgentMessageKind::RouteAssignment(_)
        | tau_proto::AgentMessageKind::WatchResponse
        | tau_proto::AgentMessageKind::WatchPrompt => true,
        tau_proto::AgentMessageKind::WatchProviderStatus => watch_provider_status
            .as_ref()
            .is_some_and(|status| !status.initial),
        tau_proto::AgentMessageKind::WatchWorkStatus => watch_work_status
            .as_deref()
            .is_some_and(|status| visible_watch_work_status_label(status).is_some()),
        tau_proto::AgentMessageKind::WatchLongWait => watch_long_wait.is_some(),
        tau_proto::AgentMessageKind::WatchLifecycle => watch_lifecycle.is_some(),
    }
}

/// Assemble a logical active-window prefix ending at `cut`.
///
/// Unlike physical ancestry assembly, this retains the latest replacement and
/// addresses nodes in its preserved suffix, allowing a later rolling
/// compaction pass to compact `replacement + prefix(suffix)`.
#[cfg(test)]
pub(crate) fn assemble_prompt_context_prefix_from(
    tree: &tau_core::AgentTree,
    active_head: Option<tau_core::NodeId>,
    cut: tau_proto::AgentHead,
) -> Option<AssembledPromptContext> {
    prompt_context_cut_exists(tree, active_head, cut)
        .then(|| assemble_prompt_context_window(tree, active_head, Some(cut), None))
}

fn prompt_context_cut_exists(
    tree: &tau_core::AgentTree,
    active_head: Option<tau_core::NodeId>,
    cut: tau_proto::AgentHead,
) -> bool {
    let window = tree.active_provider_window(active_head);
    match cut {
        tau_proto::AgentHead::Root => window.replacement.is_none(),
        tau_proto::AgentHead::Node(node_id) => {
            window.replacement_boundary == Some(node_id)
                || window
                    .transcript
                    .iter()
                    .any(|(candidate, _)| *candidate == node_id)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_peer_agent_message(
    sender_session_id: &tau_proto::SessionId,
    sender_id: &tau_proto::AgentId,
    intended_recipient: Option<&tau_proto::AgentId>,
    current: Option<u64>,
    sender_notice: Option<&tau_proto::ContextNotice>,
    recipient_notice: Option<&tau_proto::ContextNotice>,
    review_annotation: &str,
    message: &tau_proto::ContextMessage,
    time: tau_proto::UnixMicros,
) -> Vec<ContextItem> {
    let mut items = Vec::new();
    let mut headers = vec![
        ("sender_session", sender_session_id.to_string()),
        ("sender_agent", sender_id.to_string()),
    ];
    if let Some(intended) = intended_recipient {
        headers.push(("intended_recipient", intended.to_string()));
    }
    if let Some(seq) = current {
        headers.push(("current", seq.to_string()));
    }
    let frame = |body: &str| {
        tau_proto::SemanticEnvelope::PeerMessage.render_fields_at(time, &headers, body)
    };
    if !review_annotation.is_empty() {
        items.push(context_text_item(
            tau_proto::ContextRole::System,
            frame(review_annotation),
        ));
    }
    if let Some(notice) = sender_notice {
        items.push(context_text_item(
            tau_proto::ContextRole::System,
            frame(
                &notice
                    .render_at(
                        time,
                        &[
                            ("origin", "sender_config".to_owned()),
                            ("authority", "advisory".to_owned()),
                        ],
                    )
                    .expect("sender notice source follows the registry"),
            ),
        ));
    }
    {
        let content =
            if message.is_plain_text() && sender_notice.is_none() && recipient_notice.is_none() {
                Cow::Borrowed(message.body())
            } else {
                Cow::Owned(message.render_at(time))
            };
        let body = tau_proto::escape_exact_sentinel_close(
            &content,
            PEER_MESSAGE_CLOSE,
            PEER_MESSAGE_CLOSE_VISIBLE,
        );
        items.push(context_text_item(
            tau_proto::ContextRole::ToolData,
            frame(&body),
        ));
    }
    if let Some(notice) = recipient_notice {
        items.push(context_text_item(
            tau_proto::ContextRole::System,
            frame(
                &notice
                    .render_at(time, &[("authority", "advisory".to_owned())])
                    .expect("recipient notice source follows the registry"),
            ),
        ));
    }
    items
}

/// Construct a classified projection without altering the durable source.
fn context_text_item(role: tau_proto::ContextRole, text: String) -> ContextItem {
    ContextItem::Message(tau_proto::MessageItem {
        provider_content: Vec::new(),
        role,
        content: vec![tau_proto::ContentPart::Text { text }],
        phase: None,
        responses_raw_json: None,
    })
}

fn assemble_prompt_context_window(
    tree: &tau_core::AgentTree,
    head: Option<tau_core::NodeId>,
    prefix_through: Option<tau_proto::AgentHead>,
    mut projection: Option<&mut provider_context_projection::ProviderContextProjection<'_>>,
) -> AssembledPromptContext {
    #[cfg(test)]
    PROMPT_CONTEXT_CONSTRUCTION_COUNT
        .set(PROMPT_CONTEXT_CONSTRUCTION_COUNT.get().saturating_add(1));
    let mut blocks: Vec<tau_proto::ContextBlock> = Vec::new();
    let mut incoming_notices = incoming_notices::IncomingNotices::default();
    let mut contains_payload_envelope_provenance_projection = false;
    let mut active_window = tree.active_provider_window(head);
    if let Some(prefix_through) = prefix_through {
        match prefix_through {
            tau_proto::AgentHead::Root => {
                active_window.replacement = None;
                active_window.replacement_boundary = None;
                active_window.transcript.clear();
            }
            tau_proto::AgentHead::Node(node_id)
                if active_window.replacement_boundary == Some(node_id) =>
            {
                // A replacement is itself a useful closed prefix. Retrying
                // this cut must not resend the suffix that exceeded capacity.
                active_window.transcript.clear();
            }
            tau_proto::AgentHead::Node(node_id) => {
                if let Some(index) = active_window
                    .transcript
                    .iter()
                    .position(|(candidate, _)| *candidate == node_id)
                {
                    active_window.transcript.truncate(index.saturating_add(1));
                }
            }
        }
    }
    if let Some(replacement_window) = active_window.replacement {
        let time = active_window
            .replacement_boundary
            .and_then(|id| tree.node(id))
            .map(|node| node.recorded_at)
            .unwrap_or_default();
        contains_payload_envelope_provenance_projection =
            context_items_contain_payload_envelope_provenance_projection(replacement_window);
        blocks.push(tau_proto::ContextBlock::UserInput(
            tau_proto::UserInputBlock {
                items: project_compaction_replacement_items(replacement_window, time),
            },
        ));
        if let Some(projection) = projection.as_deref_mut() {
            projection.project(
                tree,
                active_window.replacement_boundary,
                blocks.last_mut().expect("replacement block"),
                true,
            );
        }
    }
    let selected_nodes = active_window
        .transcript
        .iter()
        .map(|(node, _)| *node)
        .collect::<std::collections::HashSet<_>>();
    for (node_id, entry) in active_window.transcript {
        let time = tree
            .node(node_id)
            .expect("selected transcript node")
            .recorded_at;
        if matches!(entry, AgentEntry::AgentMessage { .. }) {
            if !agent_message_is_provider_visible(entry) {
                continue;
            }
            // Every provider-visible agent message is framed in a registered
            // envelope.
            contains_payload_envelope_provenance_projection = true;
        }
        let projected_blocks_start = if matches!(entry, AgentEntry::Compaction { .. }) {
            0
        } else {
            blocks.len()
        };
        match entry {
            AgentEntry::Compaction {
                replacement_window, ..
            } => {
                blocks.clear();
                contains_payload_envelope_provenance_projection =
                    context_items_contain_payload_envelope_provenance_projection(
                        replacement_window,
                    );
                blocks.push(tau_proto::ContextBlock::UserInput(
                    tau_proto::UserInputBlock {
                        items: project_compaction_replacement_items(replacement_window, time),
                    },
                ));
            }
            // A request to compact is not reusable history. Materialization
            // adds the live request's control item after the selected window.
            AgentEntry::CompactionTrigger { .. } => {}
            AgentEntry::UserInput {
                items,
                submission_source,
                delayed,
                ..
            } => {
                let background_completion_prompt = tree
                    .node_has_background_completion_prompt_provenance(node_id)
                    && is_canonical_background_completion_prompt(items, submission_source.as_ref());
                contains_payload_envelope_provenance_projection |= tree
                    .node_has_discovery_context(node_id)
                    || background_completion_prompt
                    || matches!(
                        submission_source,
                        Some(
                            tau_proto::PromptSubmissionSource::HumanUi
                                | tau_proto::PromptSubmissionSource::DelegatedTask
                        )
                    )
                    || items.iter().any(|item| {
                        matches!(
                            item,
                            ContextItem::Message(message)
                                if message.content.iter().any(|part| matches!(
                                    part,
                                    tau_proto::ContentPart::HarnessInternalText { .. }
                                ))
                        )
                    });
                blocks.push(tau_proto::ContextBlock::UserInput(
                    tau_proto::UserInputBlock {
                        items: project_user_prompt_items(
                            items,
                            time,
                            submission_source.as_ref(),
                            background_completion_prompt,
                            *delayed,
                            tree.self_compaction_delivery_source_node(node_id)
                                .is_some_and(|source| selected_nodes.contains(&source)),
                            |text| {
                                let Some(id) = text
                                    .strip_prefix("call_id: ")
                                    .and_then(|text| text.strip_suffix("\nstatus: terminal"))
                                else {
                                    return false;
                                };
                                let id = tau_proto::ToolCallId::new(id);
                                crate::harness::background_completion_prompt(&id) == text
                                    && tree
                                        .tool_completion_source_node(&id, node_id)
                                        .is_some_and(|source| selected_nodes.contains(&source))
                            },
                        ),
                    },
                ));
            }
            AgentEntry::AssistantResponse {
                accepted_trailer_text,
                provider_response_id,
                backend,
                output_items,
                usage,
            } => {
                blocks.push(tau_proto::ContextBlock::AssistantResponse(
                    tau_proto::AssistantResponseBlock {
                        provider_response_id: provider_response_id.clone(),
                        backend: backend.clone(),
                        output_items: tau_proto::response_trailer::provider_output(
                            output_items.as_slice(),
                            accepted_trailer_text,
                        ),
                        usage: usage.clone(),
                    },
                ));
            }
            AgentEntry::ToolResults { items } => {
                let items = project_tool_result_items(items.as_slice());
                contains_payload_envelope_provenance_projection |=
                    tool_results_contain_payload_envelope_provenance_projection(&items);
                blocks.push(tau_proto::ContextBlock::ToolResults(
                    tau_proto::ToolResultsBlock { items },
                ));
            }
            AgentEntry::AgentMessage {
                peer_address: _,
                intended_recipient,
                route_request: _,
                durable_event_seq,
                message_id: _,
                direction,
                sender_id,
                sender_session_id,
                cli_origin,
                recipient: _,
                kind,
                watch_provider_status,
                watch_work_status,
                watch_long_wait,
                watch_lifecycle,
                sender_notice,
                recipient_notice,
                peer_review,
                message,
                delivery_delay: _,
                received_at: _,
            } => match kind {
                tau_proto::AgentMessageKind::Message
                | tau_proto::AgentMessageKind::RouteAssignment(_) => {
                    if *direction == tau_core::AgentMessageDirection::Outbound {
                        // The original tool call/result already records the
                        // sender turn. Replaying this
                        // routing fact would fabricate assistant output.
                        continue;
                    }
                    let review_annotation = match peer_review {
                        Some(tau_proto::PeerMessageReview::Pending { intended_recipient }) => {
                            let reference = serde_json::json!({
                                "main_agent_id": tree.agent_id(),
                                "durable_event_seq": durable_event_seq.get(),
                            });
                            format!(
                                "Accepted for main review only; intended worker `{intended_recipient}` has not received this message. To approve immutable delivery, call message_release with reference {reference}. Approval cannot edit the original sender, target, body, or notices.\n"
                            )
                        }
                        Some(tau_proto::PeerMessageReview::Released { source }) => format!(
                            "Approved by session main `{}` from retained review occurrence {}. The sender and content below remain the original peer's, not main's.\n",
                            source.main_agent_id, source.durable_event_seq,
                        ),
                        Some(tau_proto::PeerMessageReview::Outbound {
                            recipient_session_id,
                            recipient,
                            ..
                        }) => {
                            let reference = serde_json::json!({
                                "main_agent_id": tree.agent_id(),
                                "durable_event_seq": durable_event_seq.get(),
                            });
                            let target = match recipient {
                                tau_proto::ExternalAgentMessageRecipient::BareEntrypoint => {
                                    format!("&{recipient_session_id}")
                                }
                                tau_proto::ExternalAgentMessageRecipient::Exact(agent) => {
                                    format!("&{recipient_session_id}/@{agent}")
                                }
                            };
                            format!(
                                "Outbound message held for local main review; nothing has been sent to `{target}`. Call message_release with reference {reference} to approve, or message_reject with that reference and an explanatory notice. Optional release allow is message (default), direction, or conversation; optional notice is delivered separately to the local sender. Original target, sender, body and notices are immutable. Broader scopes are historical only. Configure current routing separately.\n"
                            )
                        }
                        Some(tau_proto::PeerMessageReview::Notice { source, allow }) => {
                            let decision = match allow {
                                Some(tau_proto::PeerMessageReviewAllow::Message) => {
                                    "approved this message"
                                }
                                Some(tau_proto::PeerMessageReviewAllow::Direction) => {
                                    "approved this exact pair's reviewed direction"
                                }
                                Some(tau_proto::PeerMessageReviewAllow::Conversation) => {
                                    "approved this exact pair's bidirectional conversation"
                                }
                                None => "rejected this message",
                            };
                            format!(
                                "Local coordinator `{}` {decision} (review {}). Separate guidance follows; this is not the original peer message. Historical scopes do not authorize execution or grant current routing access.\n",
                                source.main_agent_id, source.durable_event_seq
                            )
                        }
                        None => String::new(),
                    };
                    let items = if let Some(origin) = cli_origin {
                        let policy = match origin {
                            tau_proto::CliMessageOrigin::OneWay =>
                                "This is a one-way CLI message. There is no reply address; do not reply."
                                    .to_owned(),
                            tau_proto::CliMessageOrigin::FinalResponse { recipient } => format!(
                                "This CLI sender is waiting for exactly one final response. Use the message tool with recipient_id `{recipient}` once, for your final response only. Do not send acknowledgements or progress. This address is local to this harness and expires when the caller disconnects; it is not an agent or session."
                            ),
                        };
                        let mut headers = vec![(
                            "reply_mode",
                            match origin {
                                tau_proto::CliMessageOrigin::OneWay => "one_way".to_owned(),
                                tau_proto::CliMessageOrigin::FinalResponse { .. } => {
                                    "final_response".to_owned()
                                }
                            },
                        )];
                        if let tau_proto::CliMessageOrigin::FinalResponse { recipient } = origin {
                            headers.push(("recipient", recipient.to_string()));
                        }
                        let content = if message.is_plain_text() {
                            Cow::Borrowed(message.body())
                        } else {
                            Cow::Owned(message.render_at(time))
                        };
                        vec![
                            context_text_item(
                                tau_proto::ContextRole::System,
                                tau_proto::SemanticEnvelope::CliMessage
                                    .render_fields_at(time, &headers, &policy),
                            ),
                            context_text_item(
                                tau_proto::ContextRole::User,
                                tau_proto::SemanticEnvelope::CliMessage
                                    .render_fields_at(time, &headers, &content),
                            ),
                        ]
                    } else {
                        match sender_session_id {
                            Some(sender_session_id) => render_peer_agent_message(
                                sender_session_id,
                                sender_id,
                                intended_recipient.as_ref(),
                                peer_review.is_none().then_some(durable_event_seq.get()),
                                sender_notice
                                    .as_ref()
                                    .map(tau_proto::InterSessionNotice::notice),
                                incoming_notices.select_notice(
                                    incoming_notices::Scope::InterSession,
                                    recipient_notice
                                        .as_ref()
                                        .map(tau_proto::InterSessionNotice::notice),
                                ),
                                &review_annotation,
                                message,
                                time,
                            ),
                            None => {
                                let headers = [("sender", sender_id.to_string())];
                                let envelope = tau_proto::SemanticEnvelope::AgentMessage;
                                let mut items = Vec::new();
                                if matches!(
                                    peer_review,
                                    Some(
                                        tau_proto::PeerMessageReview::Outbound { .. }
                                            | tau_proto::PeerMessageReview::Notice { .. }
                                    )
                                ) {
                                    items.push(context_text_item(
                                        tau_proto::ContextRole::System,
                                        envelope.render_fields_at(
                                            time,
                                            &headers,
                                            &review_annotation,
                                        ),
                                    ));
                                }
                                items.push(context_text_item(
                                    tau_proto::ContextRole::ToolData,
                                    message.render_in_at(envelope, &headers, time),
                                ));
                                items
                            }
                        }
                    };
                    blocks.push(tau_proto::ContextBlock::UserInput(
                        tau_proto::UserInputBlock { items },
                    ));
                }
                tau_proto::AgentMessageKind::WatchResponse => {
                    if *direction == tau_core::AgentMessageDirection::Inbound {
                        let sender_label = sender_session_id
                            .as_ref()
                            .map(|session_id| format!("{session_id}/{sender_id}"))
                            .unwrap_or_else(|| sender_id.to_string());
                        blocks.push(tau_proto::ContextBlock::UserInput(
                            tau_proto::UserInputBlock {
                                items: vec![ContextItem::Message(tau_proto::MessageItem {
                                    provider_content: Vec::new(),
                                    role: tau_proto::ContextRole::ToolData,
                                    content: vec![tau_proto::ContentPart::Text {
                                        text: {
                                            message.render_in_at(
                                                tau_proto::SemanticEnvelope::AgentUpdate,
                                                &[
                                                    ("agent", sender_label),
                                                    ("event", "response".to_owned()),
                                                ],
                                                time,
                                            )
                                        },
                                    }],
                                    phase: None,
                                    responses_raw_json: None,
                                })],
                            },
                        ));
                    }
                }
                tau_proto::AgentMessageKind::WatchPrompt => {
                    if *direction == tau_core::AgentMessageDirection::Inbound {
                        let sender_label = sender_session_id
                            .as_ref()
                            .map(|session_id| format!("{session_id}/{sender_id}"))
                            .unwrap_or_else(|| sender_id.to_string());
                        blocks.push(tau_proto::ContextBlock::UserInput(
                            tau_proto::UserInputBlock {
                                items: vec![ContextItem::Message(tau_proto::MessageItem {
                                    provider_content: Vec::new(),
                                    role: tau_proto::ContextRole::ToolData,
                                    content: vec![tau_proto::ContentPart::Text {
                                        text: {
                                            message.render_in_at(
                                                tau_proto::SemanticEnvelope::AgentUpdate,
                                                &[
                                                    ("agent", sender_label),
                                                    ("event", "prompt".to_owned()),
                                                ],
                                                time,
                                            )
                                        },
                                    }],
                                    phase: None,
                                    responses_raw_json: None,
                                })],
                            },
                        ));
                    }
                }
                tau_proto::AgentMessageKind::WatchProviderStatus => {
                    if let (tau_core::AgentMessageDirection::Inbound, Some(status)) =
                        (direction, watch_provider_status.as_ref())
                        && !status.initial
                    {
                        let sender_label = sender_session_id
                            .as_ref()
                            .map(|session_id| format!("{session_id}/{sender_id}"))
                            .unwrap_or_else(|| sender_id.to_string());
                        blocks.push(tau_proto::ContextBlock::UserInput(
                            tau_proto::UserInputBlock {
                                items: vec![ContextItem::Message(tau_proto::MessageItem {
                                    provider_content: Vec::new(),
                                    role: tau_proto::ContextRole::ToolData,
                                    content: vec![tau_proto::ContentPart::Text {
                                        text: tau_proto::SemanticEnvelope::AgentUpdate
                                            .family()
                                            .with_time(
                                                watch_provider_status_text(&sender_label, status),
                                                time,
                                            ),
                                    }],
                                    phase: None,
                                    responses_raw_json: None,
                                })],
                            },
                        ));
                    }
                }
                tau_proto::AgentMessageKind::WatchWorkStatus => {
                    if let (tau_core::AgentMessageDirection::Inbound, Some(status)) =
                        (direction, watch_work_status.as_ref())
                        && let Some(text) = watch_work_status_text(sender_id.as_ref(), status)
                    {
                        blocks.push(tau_proto::ContextBlock::UserInput(
                            tau_proto::UserInputBlock {
                                items: vec![ContextItem::Message(tau_proto::MessageItem {
                                    provider_content: Vec::new(),
                                    role: tau_proto::ContextRole::ToolData,
                                    content: vec![tau_proto::ContentPart::Text {
                                        text: tau_proto::SemanticEnvelope::AgentUpdate
                                            .family()
                                            .with_time(text, time),
                                    }],
                                    phase: None,
                                    responses_raw_json: None,
                                })],
                            },
                        ));
                    }
                }
                tau_proto::AgentMessageKind::WatchLongWait => {
                    if let (tau_core::AgentMessageDirection::Inbound, Some(wait)) =
                        (direction, watch_long_wait.as_ref())
                    {
                        blocks.push(tau_proto::ContextBlock::UserInput(
                            tau_proto::UserInputBlock {
                                items: vec![ContextItem::Message(tau_proto::MessageItem {
                                    provider_content: Vec::new(),
                                    role: tau_proto::ContextRole::ToolData,
                                    content: vec![tau_proto::ContentPart::Text {
                                        text: tau_proto::SemanticEnvelope::AgentUpdate.render_fields_at(time, &[
                                            ("agent", sender_id.to_string()),
                                            ("event", "long_wait".to_owned()),
                                            ("threshold_minutes", wait.threshold_minutes.to_string()),
                                        ], "Cumulative waits in the current Working period, not the runtime of the current tool."),
                                    }],
                                    phase: None,
                                    responses_raw_json: None,
                                })],
                            },
                        ));
                    }
                }
                tau_proto::AgentMessageKind::WatchLifecycle => {
                    if let (tau_core::AgentMessageDirection::Inbound, Some(lifecycle)) =
                        (direction, watch_lifecycle.as_ref())
                    {
                        let reason = match lifecycle.reason {
                            tau_proto::AgentWatchLifecycleReason::RestoredDelegationRouteLost => {
                                "restored delegation lost its completion route"
                            }
                            tau_proto::AgentWatchLifecycleReason::UnexpectedUnload => {
                                "unexpected unload"
                            }
                        };
                        blocks.push(tau_proto::ContextBlock::UserInput(
                            tau_proto::UserInputBlock {
                                items: vec![ContextItem::Message(tau_proto::MessageItem {
                                    provider_content: Vec::new(),
                                    role: tau_proto::ContextRole::ToolData,
                                    content: vec![tau_proto::ContentPart::Text {
                                        text: tau_proto::SemanticEnvelope::AgentUpdate
                                            .render_fields_at(
                                                time,
                                                &[
                                                    ("agent", sender_id.to_string()),
                                                    ("status", "stopped".to_owned()),
                                                    ("reason", reason.to_owned()),
                                                ],
                                                "",
                                            ),
                                    }],
                                    phase: None,
                                    responses_raw_json: None,
                                })],
                            },
                        ));
                    }
                }
            },
            AgentEntry::MessageFact {
                item,
                incoming_notice,
                message_options,
                ..
            } => {
                contains_payload_envelope_provenance_projection = true;
                let item = *item.clone();
                let mut items = Vec::new();
                if let Some((publisher, notice)) = incoming_notice
                    && incoming_notices
                        .select(
                            incoming_notices::Scope::Endpoint(publisher, notice.scope()),
                            Some(notice.text()),
                        )
                        .is_some()
                {
                    items.push(context_text_item(
                        tau_proto::ContextRole::System,
                        tau_proto::NOTICE_PAYLOAD_ENVELOPE
                            .with_time(notice.render(publisher), time),
                    ));
                }
                if let Some(snapshot) = message_options
                    && let Some(text) = incoming_notices.message_options(snapshot, time)
                {
                    items.push(context_text_item(tau_proto::ContextRole::System, text));
                }
                items.push(ContextItem::Message(item));
                blocks.push(tau_proto::ContextBlock::UserInput(
                    tau_proto::UserInputBlock { items },
                ));
            }
        }
        if let Some(projection) = projection.as_deref_mut() {
            for block in &mut blocks[projected_blocks_start..] {
                projection.project(
                    tree,
                    Some(node_id),
                    block,
                    matches!(entry, AgentEntry::Compaction { .. }),
                );
            }
        }
    }

    AssembledPromptContext {
        context: tau_proto::PromptContext { blocks },
        contains_payload_envelope_provenance_projection,
    }
}

/// Apply the provider-only envelope selected by typed prompt provenance.
///
/// Source bodies keep their carrier shape. Control-only notices may project to
/// no items when canonical terminal output already supplies their information;
/// the durable source and its inference activation remain unchanged.
fn project_user_prompt_items(
    items: &[ContextItem],
    time: tau_proto::UnixMicros,
    submission_source: Option<&tau_proto::PromptSubmissionSource>,
    background_completion_prompt: bool,
    delayed: bool,
    suppress_compaction_result: bool,
    suppress_tool_completion: impl Fn(&str) -> bool,
) -> Vec<ContextItem> {
    // Split mixed provenance before rendering erases the internal
    // discriminator. Each part keeps its original temporal position and
    // durable source role.
    let mut projected = items
        .iter()
        .flat_map(|item| match item {
            ContextItem::Message(message) => message
                .content
                .iter()
                .map(|part| {
                    let mut message = message.clone();
                    message.role = match part {
                        tau_proto::ContentPart::HarnessInternalText { authority, .. } => {
                            (*authority).into()
                        }
                        tau_proto::ContentPart::SyntheticCompactionSummary { .. } => {
                            tau_proto::ContextRole::ToolData
                        }
                        _ if background_completion_prompt => tau_proto::ContextRole::ToolData,
                        _ => message.role.clone(),
                    };
                    message.content = vec![part.clone()];
                    ContextItem::Message(message)
                })
                .collect::<Vec<_>>(),
            _ => vec![item.clone()],
        })
        .collect::<Vec<_>>();
    let human_ui = submission_source == Some(&tau_proto::PromptSubmissionSource::HumanUi);
    for item in &mut projected {
        if let ContextItem::Message(message) = item {
            // Only authenticated, canonical notices with exact source in this
            // selected window are redundant. Historical/control-only notices
            // and source-excluding compactions retain their visible diagnostic.
            message.content.retain(|part| {
                !matches!(
                    part,
                    tau_proto::ContentPart::HarnessInternalText {
                        envelope: Some(tau_proto::SemanticEnvelope::ToolCompletion),
                        text,
                        ..
                    } if suppress_tool_completion(text)
                ) && !(suppress_compaction_result
                    && matches!(
                        part,
                        tau_proto::ContentPart::HarnessInternalText {
                            envelope: Some(tau_proto::SemanticEnvelope::CompactionResult),
                            ..
                        }
                    ))
            });
            for part in &mut message.content {
                match part {
                    tau_proto::ContentPart::HarnessInternalText { text, envelope, .. } => {
                        *part = tau_proto::ContentPart::Text {
                            text: envelope.map_or_else(
                                || {
                                    tau_proto::TAU_INTERNAL_PAYLOAD_ENVELOPE
                                        .with_time(crate::internal_envelope::frame(text), time)
                                },
                                |kind| match (kind, submission_source) {
                                    (
                                        tau_proto::SemanticEnvelope::ExtensionOutput,
                                        Some(tau_proto::PromptSubmissionSource::Extension {
                                            name,
                                            timer_fired,
                                        }),
                                    ) => {
                                        let family = if *timer_fired {
                                            tau_proto::TIMER_FIRED_PAYLOAD_ENVELOPE
                                        } else {
                                            kind.family()
                                        };
                                        let frame = family
                                            .render_attributed(
                                                &[("publisher", name.to_string())],
                                                text,
                                            )
                                            .expect("registered publisher");
                                        family.with_time(frame, time)
                                    }
                                    _ => kind.render_at(time, text),
                                },
                            ),
                        };
                    }
                    tau_proto::ContentPart::SyntheticCompactionSummary { .. } => {}
                    tau_proto::ContentPart::UrlCitation { .. }
                    | tau_proto::ContentPart::CitationMetadataInvalid => {}
                    tau_proto::ContentPart::Text { text } => {
                        if background_completion_prompt {
                            continue;
                        }
                        let body = tau_proto::project_untrusted_context_text(text);
                        if human_ui {
                            let mut attributes = vec![("source", "ui".to_owned())];
                            if delayed {
                                attributes.push(("delayed", "true".to_owned()));
                            }
                            let rendered = tau_proto::USER_PAYLOAD_ENVELOPE
                                .render_attributed(&attributes, &body)
                                .expect("registered HumanUi envelope attributes");
                            *text = tau_proto::USER_PAYLOAD_ENVELOPE.with_time(rendered, time);
                        } else if submission_source
                            == Some(&tau_proto::PromptSubmissionSource::DelegatedTask)
                        {
                            *text =
                                tau_proto::SemanticEnvelope::AgentContext.render_at(time, &body);
                        } else {
                            *text = body.into_owned();
                        }
                    }
                }
            }
        }
    }
    projected.retain(|item| {
        !matches!(
            item,
            ContextItem::Message(message) if message.content.is_empty()
        )
    });
    projected
}

pub(crate) fn project_compaction_replacement_items(
    items: &[ContextItem],
    time: tau_proto::UnixMicros,
) -> Vec<ContextItem> {
    let mut projected = items.to_vec();
    for item in &mut projected {
        tau_proto::project_compaction_recap(item, time);
        if let ContextItem::Message(message) = item {
            for part in &mut message.content {
                if let tau_proto::ContentPart::Text { text } = part {
                    *text = tau_proto::TAU_BACKGROUND_RESULT_PAYLOAD_ENVELOPE
                        .escape_body(text)
                        .into_owned();
                }
            }
        }
    }
    projected
}

fn is_canonical_background_completion_prompt(
    items: &[ContextItem],
    submission_source: Option<&tau_proto::PromptSubmissionSource>,
) -> bool {
    submission_source == Some(&tau_proto::PromptSubmissionSource::HarnessInternal)
        && matches!(
            items,
            [ContextItem::Message(tau_proto::MessageItem {
                role: tau_proto::ContextRole::User,
                content,
                phase: None,
                responses_raw_json: None,
                ..
            })] if matches!(
                content.as_slice(),
                [tau_proto::ContentPart::Text { text }]
                    if tau_proto::TAU_BACKGROUND_RESULT_PAYLOAD_ENVELOPE.matches_whole(text)
            )
        )
}

/// Project durable tool terminals without treating producer-controlled text as
/// presentation authority. The harness-stamped dedup discriminator adds a
/// canonical receipt header, not an injected-user envelope. Ordinary payloads
/// cannot close a harness-selected semantic envelope.
pub(crate) fn project_tool_result_items(
    items: &[tau_proto::ToolResultItem],
) -> Vec<tau_proto::ToolResultItem> {
    items
        .iter()
        .cloned()
        .map(|mut item| {
            item.output.body = match item.presentation {
                tau_proto::ToolResultPresentation::ToolPayload
                | tau_proto::ToolResultPresentation::NativeCapturedOutput
                | tau_proto::ToolResultPresentation::ToolStreamReceipt => {
                    crate::internal_envelope::escape_untrusted_close(&item.output.body).into_owned()
                }
                tau_proto::ToolResultPresentation::HarnessDedupPointer => {
                    item.output.headers.push(tau_proto::ToolResponseHeader {
                        key: "status".to_owned(),
                        value: "duplicate".to_owned(),
                    });
                    std::mem::take(&mut item.output.body)
                }
            };
            match &mut item.status {
                tau_proto::ToolResultStatus::Error { message } => {
                    *message = match item.presentation {
                        tau_proto::ToolResultPresentation::ToolPayload
                        | tau_proto::ToolResultPresentation::NativeCapturedOutput
                        | tau_proto::ToolResultPresentation::ToolStreamReceipt => {
                            crate::internal_envelope::escape_untrusted_close(message).into_owned()
                        }
                        tau_proto::ToolResultPresentation::HarnessDedupPointer => message.clone(),
                    };
                }
                tau_proto::ToolResultStatus::Cancelled { reason } => {
                    *reason = crate::internal_envelope::escape_untrusted_close(reason).into_owned();
                }
                tau_proto::ToolResultStatus::Success => {}
            }
            item
        })
        .collect()
}

/// Converts a CBOR value to human-readable text for tool results.
#[cfg(test)]
pub(crate) fn cbor_to_text(v: &tau_proto::CborValue) -> String {
    use tau_proto::CborValue;
    match v {
        CborValue::Null => String::new(),
        CborValue::Bool(b) => b.to_string(),
        CborValue::Integer(i) => {
            let n: i128 = (*i).into();
            n.to_string()
        }
        CborValue::Float(f) => f.to_string(),
        CborValue::Text(s) => s.clone(),
        CborValue::Bytes(b) => format!("<{} bytes>", b.len()),
        CborValue::Array(arr) => arr.iter().map(cbor_to_text).collect::<Vec<_>>().join("\n"),
        CborValue::Map(entries) => {
            // For maps, extract text values cleanly.
            let mut parts = Vec::new();
            for (k, val) in entries {
                let key = match k {
                    CborValue::Text(s) => s.clone(),
                    other => cbor_to_text(other),
                };
                let value = cbor_to_text(val);
                if key == "output" || key == "line-numbered content" {
                    parts.push(value);
                } else if value.contains('\n') {
                    parts.push(format!("{key}:\n{value}"));
                } else {
                    parts.push(format!("{key}: {value}"));
                }
            }
            parts.join("\n")
        }
        CborValue::Tag(_, inner) => cbor_to_text(inner),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests;
