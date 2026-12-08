use tau_proto::{BackgroundSupport, ToolName, ToolSpec, ToolType};
/// Register main-only control over currently advertised native lanes.
pub(super) fn tool_spec() -> ToolSpec {
    let parameters = serde_json::json!({
        "type": "object",
        "properties": {
            "operation": {"type":"string", "enum":["list", "assign", "clear"]},
            "source": {"type":"string"},
            "target": {"type":"string"},
            "generation": {"type":"string"}
        },
        "required": ["operation"],
        "additionalProperties": false
    });
    ToolSpec {
        name: ToolName::new("route"),
        model_visible_name: None,
        description: Some("List bridge resources and assignments, assign the main's whole capability on one resource to a loaded worker, or clear an exact assignment generation.".into()),
        tool_type: ToolType::Function,
        parameters: Some(parameters),
        format: None,
        tags: vec![],
        enabled_by_default: true,
        background_support: Some(BackgroundSupport::Never),
        provider_scope: None,
        cancellable: false,
        examples: vec![],
    }
}
