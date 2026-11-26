//! Policy registration for the harness-owned status trailer.

use tau_proto::{BackgroundSupport, ToolName, ToolSpec, ToolType};

/// Preserve the role selector without defining a callable provider schema.
pub(crate) fn tool_spec() -> ToolSpec {
    ToolSpec {
        cancellable: false,
        provider_scope: None,
        name: ToolName::new("status"),
        model_visible_name: None,
        description: Some("Report work status through assistant message trailers.".to_owned()),
        tool_type: ToolType::Function,
        parameters: None,
        format: None,
        tags: Vec::new(),
        enabled_by_default: true,
        background_support: Some(BackgroundSupport::Never),
        examples: Vec::new(),
    }
}
