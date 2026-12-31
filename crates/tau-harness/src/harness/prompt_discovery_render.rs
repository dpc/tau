//! Content-only inputs retained by an undelivered prompt's unique continuation.

use super::*;

/// Invocation authority transferred to the prompt runtime, not the renderer.
pub(super) type MediaGrants = Vec<(tau_proto::ToolMedia, super::codemode_routing::PrintGrant)>;

/// One discovery projection shared by direct tools, exec and prompt templates.
#[derive(Clone, Default)]
pub(super) struct DelegateCatalog {
    /// Visible role names and descriptions for the harness contribution.
    pub(super) context: serde_json::Value,
    /// Matching role suffix for agent_start.
    pub(super) hint: String,
}

/// Route and runtime capabilities frozen at materialization.
#[derive(Clone, Default)]
pub(super) struct PromptRenderMetadata {
    /// Role hints must not drift during discovery refresh.
    pub(super) delegates: DelegateCatalog,
    /// Enabled extension names, including connected instances.
    pub(super) enabled: Vec<String>,
    /// Extension instances that were Ready at materialization.
    pub(super) active: Vec<String>,
    /// Media helpers backed by the original prompt grants.
    pub(super) media: Vec<tau_proto::ToolMedia>,
    /// Window baseline for both initial and deferred discovery rendering.
    pub(super) exec_catalog: Option<super::catalog_window::Baseline>,
    /// Model tags from the declaration that owned the original render.
    pub(super) tags: Vec<tau_proto::ModelTag>,
    /// Whether the original route allowed batched tool calls.
    pub(super) parallel_tool_calls: bool,
}

impl PromptRenderMetadata {
    /// Can a provider declare new tools without replacing its prefix?
    pub(super) fn incremental_tools(&self) -> bool {
        self.tags
            .iter()
            .any(|tag| tag.as_str() == "tools:incremental")
    }

    /// Capture metadata for an effective or provisional route.
    pub(super) fn capture(
        h: &Harness,
        model: Option<&ModelId>,
        specs: &[tau_proto::ToolSpec],
    ) -> (Self, MediaGrants) {
        let info = model.and_then(|id| h.provider_runtime.model_info.get(id));
        let mut grants = Vec::new();
        if let Some(model) = model
            && specs
                .iter()
                .any(|spec| spec.name.as_str() == crate::codemode::NAME)
        {
            for media in [tau_proto::ToolMedia::Image, tau_proto::ToolMedia::Audio] {
                if let Some(grant) = h.print_grant(model, specs, media) {
                    grants.push((media, grant));
                }
            }
        }
        let metadata = Self {
            delegates: h.delegate_catalog(),
            enabled: h
                .extensions
                .enabled_names
                .iter()
                .cloned()
                .chain(
                    h.extensions
                        .entries
                        .values()
                        .map(|entry| entry.name.to_string()),
                )
                .collect(),
            active: h
                .extensions
                .entries
                .values()
                .filter(|entry| entry.state == path_crate_extension::ExtensionState::Ready)
                .map(|entry| entry.name.to_string())
                .collect(),
            media: grants.iter().map(|(media, _)| *media).collect(),
            exec_catalog: None,
            tags: info.map_or_else(Vec::new, |info| info.tags.clone()),
            parallel_tool_calls: info.is_none_or(|info| info.supports_parallel_tool_calls),
        };
        (metadata, grants)
    }
}

/// Captured render surface needed for a discovery refresh.
#[derive(Clone)]
pub(crate) struct PromptDiscoveryRender {
    /// Discovery revision represented by the current request bytes.
    pub(crate) revision: u64,
    /// Original role, without selecting a new dispatch role on refresh.
    pub(crate) role: String,
    /// Original template capabilities, not later runtime declarations.
    pub(super) metadata: PromptRenderMetadata,
    /// Exact prompt capability surface, including hidden/hosted distinctions.
    pub(crate) capabilities: Vec<tau_proto::ToolSpec>,
    /// Original sorted provider-fragment inputs, not a new tool registration
    /// scan.
    pub(crate) providers: Vec<tau_core::ToolProvider>,
    /// Original effective capability names used for fragment selection.
    pub(crate) effective_names: HashSet<ToolName>,
    /// Provenance guidance required by the unchanged canonical history.
    pub(crate) history_provenance: bool,
}

/// A live checkpoint callback paused before materialization, never replay
/// repair.
pub(crate) struct DiscoveryCheckpointResume {
    /// Loaded runtime route that owns this callback.
    pub(crate) cid: AgentId,
    /// Exact prompt identity committed by the original checkpoint.
    pub(crate) prompt_id: AgentPromptId,
    /// Runtime incarnation that must still own this checkpoint.
    pub(crate) runtime_incarnation: u64,
    /// Original content-free timing owner, without starting another request.
    pub(crate) timing: Option<super::prompt_materialization_timing::PromptMaterializationTiming>,
}
