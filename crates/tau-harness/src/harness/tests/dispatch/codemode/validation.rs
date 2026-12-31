use serde_json::json;

use super::*;

#[test]
fn nested_schema_failures_explain_constraints_without_echoing_arguments() {
    let td = TempDir::new().expect("state");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    enable_worker(&mut h, Codemode::Hybrid);
    connect_ready_configured_extension(
        &mut h,
        "validator",
        "validator",
        tau_proto::ClientKind::Tool,
    );
    let mut spec = shared_test_tool_spec("validate_fixture");
    spec.exec_signature = Some("(*, query: str, options: dict = ...) -> str".into());
    let choices = (0..30)
        .map(|i| format!("choice_{i}_{}", "a".repeat(80)))
        .collect::<Vec<_>>();
    spec.parameters = Some(json!({
        "type": "object",
        "properties": {
            "query": {"type": "string"},
            "options": {
                "type": "object",
                "properties": {
                    "delay_seconds": {"type": "integer", "minimum": 10},
                    "interval_seconds": {"type": "integer", "minimum": 60},
                    "mode": {"enum": choices},
                    "labels": {"type": "object", "additionalProperties": {"type": "integer"}}
                },
                "additionalProperties": false
            }
        },
        "required": ["query"],
        "additionalProperties": false
    }));
    h.tool_routing
        .registry
        .register(&crate::test_connection_id("validator"), spec);
    let prompt = start_exec_prompt(&mut h, true);
    let code = r#"
def reject(call, expected):
    try:
        call()
    except RuntimeError as exc:
        message = str(exc)
        assert expected in message, message
        assert 'private_token' not in message, message
        assert len(message) < 1250, len(message)
        return message
    assert False, 'invalid arguments were accepted'

reject(lambda: tools.validate_fixture(), 'missing required argument(s): `query`')
reject(lambda: tools.validate_fixture(query='private_token', options={'delay_seconds': 5}),
       '$.options.delay_seconds: must be at least 10')
reject(lambda: tools.validate_fixture(query='private_token', options={'interval_seconds': 30}),
       '$.options.interval_seconds: must be at least 60')
reject(lambda: tools.validate_fixture(query='private_token', private_token='secret'),
       'unexpected argument(s); allowed fields: `options`, `query`')
reject(lambda: tools.validate_fixture(query='private_token', options={'labels': {'private_token': 'secret'}}),
       '$.options.labels.*: expected integer, got string')
enum_error = reject(lambda: tools.validate_fixture(query='private_token', options={'mode': 'private_token'}),
                    '$.options.mode: invalid enum value; allowed values: `choice_0_')
assert 'and more' in enum_error and 'choice_16_' not in enum_error, enum_error
print('caught schema failures', end='')
"#;
    assert_snippet(&mut h, &prompt, code, "caught schema failures");
    assert!(nested_calls(&h, "outer", "validate_fixture").is_empty());
    h.shutdown().expect("shutdown");
}
