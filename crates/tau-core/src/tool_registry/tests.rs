use tau_proto::{CborValue, ToolExample, ToolType, validate_tool_arguments};

use super::*;

fn strict_tool(parameters: serde_json::Value) -> ToolSpec {
    ToolSpec {
        exec_signature: None,
        cancellable: false,
        provider_scope: None,
        name: ToolName::new("strict"),
        model_visible_name: None,
        description: Some("strict test tool".to_owned()),
        tool_type: ToolType::Function,
        parameters: Some(parameters),
        format: None,
        enabled_by_default: true,
        tags: Vec::new(),
        background_support: None,
        examples: Vec::new(),
    }
}

/// A live route-only replacement fences both peer requests and calls that
/// froze a previously callable version of the registration.
#[test]
fn route_backing_only_replacement_stops_direct_routing() {
    let mut registry = ToolRegistry::new();
    let mut tool = strict_tool(serde_json::json!({"type":"object"}));
    let request = ToolRequest {
        call_id: "guess".into(),
        tool_name: tool.name.clone(),
        tool_type: ToolType::Function,
        arguments: CborValue::Map(vec![]),
        agent_id: tau_proto::AgentId::parse("agent").expect("agent id"),
        originator: tau_proto::PromptOriginator::User,
    };
    let source = test_connection_id("bridge");
    registry.register(&source, tool.clone());
    assert!(registry.route_tool_request(request.clone()).is_ok());
    tool.tags.push(tau_proto::ToolTag::new(
        tau_proto::ROUTE_BACKING_ONLY_TOOL_TAG,
    ));
    registry.register(&source, tool);
    assert!(registry.resolve_provider("strict").is_some());
    assert!(matches!(
        registry.route_tool_request(request),
        Err(ToolRouteError::NoProvider { .. })
    ));
}

/// Replacing a declaration must replace its derived signature, never the wire
/// spec.
#[test]
fn registration_resolves_bounded_signatures_on_every_replacement() {
    use serde_json::json;
    let mut registry = ToolRegistry::new();
    let mut tool = strict_tool(json!({
        "type":"object", "properties":{"path":{"type":"string"}, "depth":{"type":"integer"}},
        "required":["path"], "additionalProperties":false
    }));
    tool.model_visible_name = Some(ToolName::new("walk"));
    let mut check = |tool: &ToolSpec, expected: &str, explicit: bool| {
        assert!(
            registry
                .register(&test_connection_id("ext"), tool.clone())
                .errors
                .is_empty()
        );
        let provider = registry.resolve_provider("strict").expect("registered");
        assert_eq!(&provider.tool, tool);
        assert_eq!(provider.exec_signature(), Some(expected));
        assert_eq!(provider.has_generated_exec_signature(), !explicit);
    };
    check(&tool, "(*, depth: int = ..., path: str) -> object", false);
    tool.exec_signature = Some("(*, path: str) -> list".into());
    check(&tool, "(*, path: str) -> list", true);
    tool.exec_signature = Some("() -> str\nbogus()".into());
    tool.parameters = Some(json!({"type":"object","additionalProperties":false}));
    check(&tool, "() -> object", false);
    tool.exec_signature = None;
    tool.parameters = Some(json!({"properties":{
        "nested":{"type":"object","properties":{"ignore":{}}},
        "class":{"type":"boolean"},"bad\nkey\u{85}":{"type":"array"}
    }}));
    check(
        &tool,
        r#"(*, nested: dict = ..., **kwargs) -> object; kwargs: "bad\nkey\u0085": list = ..., "class": bool = ..."#,
        false,
    );
    for schema in [
        None,
        Some(json!({})),
        Some(json!({"properties":{"long".repeat(500):{}}})),
    ] {
        tool.parameters = schema;
        check(&tool, "(**kwargs) -> object", false);
    }
}

#[test]
fn invalid_tool_example_rejects_registration() {
    let mut tool = strict_tool(serde_json::json!({
        "type": "object",
        "properties": { "path": { "type": "string" } },
        "required": ["path"],
        "additionalProperties": false
    }));
    tool.examples.push(ToolExample {
        id: "bad".to_owned(),
        title: None,
        arguments: CborValue::Map(vec![(
            CborValue::Text("path".to_owned()),
            CborValue::Integer(1.into()),
        )]),
        note: None,
        subcommand: None,
    });

    let mut registry = ToolRegistry::new();
    let report = registry.register(&test_connection_id("ext"), tool);

    assert!(registry.providers_for("strict").is_empty());
    assert_eq!(report.errors.len(), 1);
    assert!(
        report.errors[0]
            .to_string()
            .contains("$.path: expected string")
    );
}

/// Ensures example registration uses ordinary exact enum validation, accepts
/// equal mixed numeric representations without rewriting them, and still
/// rejects unequal values.
#[test]
fn numeric_enum_examples_register_without_argument_repair() {
    let mut valid = strict_tool(serde_json::json!({
        "type": "object",
        "properties": {
            "value": { "type": "number", "enum": [1] }
        },
        "required": ["value"],
        "additionalProperties": false
    }));
    let arguments = CborValue::Map(vec![(
        CborValue::Text("value".to_owned()),
        CborValue::Float(1.0),
    )]);
    valid.examples.push(ToolExample {
        id: "mixed-number".to_owned(),
        title: None,
        arguments: arguments.clone(),
        note: None,
        subcommand: None,
    });

    let original_arguments = arguments.clone();
    validate_tool_arguments(&valid, &arguments).expect("mixed representation is valid");
    assert_eq!(arguments, original_arguments);

    let mut registry = ToolRegistry::new();
    let report = registry.register(&test_connection_id("valid"), valid);
    assert!(report.errors.is_empty());
    let registered = registry
        .resolve_provider("strict")
        .expect("valid example registers");
    assert_eq!(registered.tool.examples[0].arguments, arguments);

    let mut invalid = strict_tool(serde_json::json!({
        "type": "number",
        "enum": [1]
    }));
    invalid.examples.push(ToolExample {
        id: "unequal-number".to_owned(),
        title: None,
        arguments: CborValue::Float(1.5),
        note: None,
        subcommand: None,
    });
    let mut invalid_registry = ToolRegistry::new();
    let report = invalid_registry.register(&test_connection_id("invalid"), invalid);
    assert_eq!(report.errors.len(), 1);
    assert!(invalid_registry.providers_for("strict").is_empty());
}

#[test]
fn internal_tools_preserve_independent_registration_groups() {
    let mut registry = ToolRegistry::new();
    let mut self_tool = strict_tool(serde_json::json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false
    }));
    self_tool.name = ToolName::new("compact");
    self_tool.enabled_by_default = false;
    let mut cross_tool = self_tool.clone();
    cross_tool.name = ToolName::new("agent_compact");

    registry.register_internal_with_group(
        &test_connection_id("harness"),
        self_tool,
        ToolGroup {
            name: tau_proto::ToolGroupName::new("compaction"),
            prompt_fragment: None,
        },
    );
    registry.register_internal_with_group(
        &test_connection_id("harness"),
        cross_tool,
        ToolGroup {
            name: tau_proto::ToolGroupName::new("cross_agent_compaction"),
            prompt_fragment: None,
        },
    );

    assert_eq!(
        registry
            .resolve_provider("compact")
            .and_then(|provider| provider.tool_group.as_ref())
            .map(|group| group.name.as_str()),
        Some("compaction")
    );
    assert_eq!(
        registry
            .resolve_provider("agent_compact")
            .and_then(|provider| provider.tool_group.as_ref())
            .map(|group| group.name.as_str()),
        Some("cross_agent_compaction")
    );
}

/// Harness-owned tools are authoritative even if an extension registered the
/// same name first, and the displaced connection no longer retains ownership.
#[test]
fn internal_registration_preempts_extension_owner() {
    let mut registry = ToolRegistry::new();
    let mut tool = strict_tool(serde_json::json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false
    }));
    tool.name = ToolName::new("message");

    assert!(
        registry
            .register(&test_connection_id("extension"), tool.clone())
            .errors
            .is_empty()
    );
    assert!(
        registry
            .register_internal(&test_connection_id("harness"), tool)
            .errors
            .is_empty()
    );

    let provider = registry
        .resolve_provider("message")
        .expect("internal provider replaces extension provider");
    assert_eq!(provider.connection_id.as_str(), "harness");
    assert_eq!(provider.kind, ToolProviderKind::Internal);
    assert!(
        registry
            .unregister_connection(&test_connection_id("extension"))
            .is_empty()
    );
    assert_eq!(
        registry
            .resolve_provider("message")
            .map(|provider| provider.connection_id.as_str()),
        Some("harness")
    );
}

/// Builds a validated connection identifier used by this test module.
fn test_connection_id(value: impl AsRef<str>) -> tau_proto::ConnectionId {
    tau_proto::ConnectionId::parse(value.as_ref())
        .expect("test connection id must satisfy the identifier grammar")
}
