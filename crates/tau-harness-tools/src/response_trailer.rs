//! Policy registrations for harness-owned assistant response trailers.

use tau_proto::{BackgroundSupport, ToolName, ToolSpec, ToolType};

/// Preserve the role selector without defining a callable provider schema.
pub(crate) fn tool_spec(name: &str, description: &str, enabled_by_default: bool) -> ToolSpec {
    ToolSpec {
        cancellable: false,
        provider_scope: None,
        name: ToolName::new(name),
        model_visible_name: None,
        description: Some(description.to_owned()),
        tool_type: ToolType::Function,
        parameters: None,
        format: None,
        tags: Vec::new(),
        enabled_by_default,
        background_support: Some(BackgroundSupport::Never),
        examples: Vec::new(),
    }
}
