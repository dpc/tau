//! Content-only inputs retained by an undelivered prompt's unique continuation.

use super::*;

/// Selected route metadata that can affect rendering, frozen at
/// materialization.
#[derive(Clone)]
pub(super) struct PromptModelMetadata {
    /// Window baseline for both initial and deferred discovery rendering.
    pub(super) exec_catalog: Option<String>,
    /// Model tags from the declaration that owned the original render.
    pub(super) tags: Vec<tau_proto::ModelTag>,
    /// Whether the original route allowed batched tool calls.
    pub(super) parallel_tool_calls: bool,
}

impl PromptModelMetadata {
    /// Can a provider declare new tools without replacing its prefix?
    pub(super) fn incremental_tools(&self) -> bool {
        self.tags
            .iter()
            .any(|tag| tag.as_str() == "tools:incremental")
    }

    /// Capture metadata for an effective or provisional route.
    pub(super) fn capture(info: Option<&ProviderModelInfo>) -> Self {
        Self {
            exec_catalog: None,
            tags: info.map_or_else(Vec::new, |info| info.tags.clone()),
            parallel_tool_calls: info.is_none_or(|info| info.supports_parallel_tool_calls),
        }
    }
}

/// Captured render surface needed for a discovery refresh.
#[derive(Clone)]
pub(crate) struct PromptDiscoveryRender {
    /// Discovery revision represented by the current request bytes.
    pub(crate) revision: u64,
    /// Original role, without selecting a new dispatch role on refresh.
    pub(crate) role: String,
    /// Exact route's model metadata, not a later provider declaration.
    pub(super) model_metadata: PromptModelMetadata,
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
