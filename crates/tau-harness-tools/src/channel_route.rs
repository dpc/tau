use tau_proto::{BackgroundSupport, ToolName, ToolSpec, ToolType};

/// Register canonical-main control of one exact peer connection.
pub(super) fn session_connect_spec() -> ToolSpec {
    let mut spec = tool_spec();
    spec.name = ToolName::new("session_connect");
    spec.exec_signature = Some("(*, operation: 'offer' | 'accept' | 'inspect' | 'list' | 'revoke', peer: str = ..., generation: str = ...) -> list | dict; list takes neither field; offer, accept and inspect require only peer; revoke requires peer and the local.generation from list".into());
    spec.description = Some("Manage local consent to a peer session. Use list with neither peer nor generation. Offer a connection, accept a peer's offer, or inspect both live decisions with peer only. Revoke with peer and the local.generation from list; the peer may be offline.".into());
    spec.parameters = Some(serde_json::json!({"type":"object", "properties":{
        "operation":{"type":"string","enum":["offer","accept","inspect","list","revoke"]},
        "peer":{"type":"string","description":"Bare session ID or &session. Omit for list."},
        "generation":{"type":"string","description":"Required for revoke only. Use local.generation from list."}
    },"required":["operation"],"additionalProperties":false}));
    spec
}
/// Separate native reads and controls from sending messages.
pub(super) fn action_spec() -> ToolSpec {
    let mut spec = tool_spec();
    spec.name = ToolName::new("channel_action");
    spec.exec_signature = Some("(*, destination: str, operation: str, options: dict = ...) -> object; use 'describe' on !bridge/room for authorized actions, options and attachment modes".into());
    spec.description = Some("Describe the operations you can perform on an exact bridge resource, or run a named control or read. Send to the same resource with message.".into());
    spec.parameters = Some(serde_json::json!({"type":"object", "properties":{
        "destination":{"type":"string","description":"Native address, e.g. !bridge/room"}, "operation":{"type":"string"}, "options":{"type":"object"}
    }, "required":["destination","operation"], "additionalProperties":false}));
    spec
}
/// Register main-only control over currently advertised native lanes.
pub(super) fn tool_spec() -> ToolSpec {
    let parameters = serde_json::json!({
        "type": "object",
        "properties": {
            "operation": {"type":"string", "enum":["list", "assign", "forward", "deny", "delete", "clear", "notify"]},
            "purpose": {"type":"string", "description":"Required for new assignments, forwards and targeted denials. Explain this rule (up to 4096 bytes)."},
            "current":{"type":"string","description":"With forward: copy this inbound current (native: route.current) to the worker too. Omit source to assign the exact sender, or specify a covering session or bridge resource. Retry the copy only with forward, generation and current."},
            "source": {"type":"string"},
            "target": {"type":"string"},
            "generation": {"type":"string"}
        },
        "additionalProperties": false
    });
    ToolSpec {
        exec_signature: Some("(*, operation: 'list' | 'assign' | 'forward' | 'deny' | 'delete' | 'clear' | 'notify' = ..., source: str = ..., target: str = ..., purpose: str = ..., current: str = ..., generation: str = ...) -> dict | str; main manages bridge and peer routes; include purpose for new assignments, forwards and targeted denials; forward !cli-… to @worker once to delegate request, schema and reply together".into()),
        name: ToolName::new("route"),
        model_visible_name: None,
        description: Some("List routes (default; stats count native denials and committed peer and reconciled bridge ingress since restart or rule change). Forward a source to a loaded local target with a purpose. Use !bridge/room, &B/@bob for two-way access to Bob, or &B for all B senders (send access only to B's main). Most specific source wins. Deny blocks inbound messages; deny with target blocks that worker sending to an exact peer actor. Delete one source rule with optional generation, clear by generation, or retry a worker notice with notify. Clear conflicting rules first. For a pending !cli-… address, forward with target @worker and purpose only. This sends the original request and schema and transfers the reply reminder. Do not send the task separately.".into()),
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
