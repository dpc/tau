use tau_proto::{BackgroundSupport, ToolName, ToolSpec, ToolType};

/// Register canonical-main control of one exact peer connection.
pub(super) fn session_connect_spec() -> ToolSpec {
    let mut spec = tool_spec();
    spec.name = ToolName::new("session_connect");
    spec.description = Some("Manage local consent to a peer session. Offer a connection, accept a peer's offer, inspect both live decisions, list local decisions, or revoke one local generation.".into());
    spec.parameters = Some(serde_json::json!({"type":"object", "properties":{
        "operation":{"type":"string","enum":["offer","accept","inspect","list","revoke"]},
        "peer":{"type":"string"},"generation":{"type":"string"}
    },"required":["operation"],"additionalProperties":false}));
    spec
}
/// Separate native reads and controls from sending messages.
pub(super) fn action_spec() -> ToolSpec {
    let mut spec = tool_spec();
    spec.name = ToolName::new("channel_action");
    spec.description = Some("Describe the operations you can perform on an exact bridge resource, or run a named control or read. Send to the same resource with message.".into());
    spec.parameters = Some(serde_json::json!({"type":"object", "properties":{
        "destination":{"type":"string"}, "operation":{"type":"string"}, "options":{"type":"object"}
    }, "required":["destination","operation"], "additionalProperties":false}));
    spec
}
/// Register main-only control over currently advertised native lanes.
pub(super) fn tool_spec() -> ToolSpec {
    let parameters = serde_json::json!({
        "type": "object",
        "properties": {
            "operation": {"type":"string", "enum":["list", "assign", "forward", "deny", "delete", "clear", "notify", "reject"]},
            "purpose": {"type":"string", "description":"Required for new assignments, forwards and peer denials. Explain this rule (up to 4096 bytes)."},
            "current":{"type":"string","description":"With forward: copy this inbound current (native: route.current) to the worker too. Omit source to assign the exact sender, or specify a covering bridge resource. Retry the copy only with forward, generation and current."},
            "source": {"type":"string"},
            "target": {"type":"string"},
            "request": {"type":"string","description":"Assign or reject a native bridge request delivered to your main."},
            "generation": {"type":"string"}
        },
        "additionalProperties": false
    });
    ToolSpec {
        exec_signature: None,
        name: ToolName::new("route"),
        model_visible_name: None,
        description: Some("List routes (default; stats count native denials and committed peer and reconciled bridge ingress since restart or rule change), assign the main's whole capability on one bridge resource or exact peer lane to a loaded local worker, clear an assignment generation, or retry its worker notice with notify. A peer source &B/@bob means messages authenticated as B/bob; forward with source, target and purpose for two-way access. Add current to hand off that message. Use bare bridge locators without !route:. On advertised native sources use deny to refuse intake (legacy probes see inactive), delete to remove one exact rule with optional generation. Most specific rule wins. Peer deny with target blocks that worker sending to the source; without target blocks inbound messages. Clear conflicting rules first.".into()),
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
