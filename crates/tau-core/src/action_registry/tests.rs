use tau_actions::{ACTION_SCHEMA_VERSION, ActionArg, ActionArgKind, ActionCommand, ActionSchema};
use tau_proto::{ActionInvocationId, CborValue, SessionId};

use super::*;

fn schema(action_id: &str) -> ActionSchema {
    ActionSchema {
        version: ACTION_SCHEMA_VERSION,
        roots: vec![ActionCommand {
            name: ":email".to_owned(),
            description: "Email approvals".to_owned(),
            action_id: None,
            args: Vec::new(),
            children: vec![ActionCommand {
                name: "out".to_owned(),
                description: "Outgoing".to_owned(),
                action_id: None,
                args: Vec::new(),
                children: vec![ActionCommand {
                    name: "approve".to_owned(),
                    description: "Approve".to_owned(),
                    action_id: Some(action_id.to_owned()),
                    args: vec![
                        ActionArg {
                            name: "id".to_owned(),
                            description: "Approval id".to_owned(),
                            required: true,
                            suggestions: Vec::new(),
                            kind: ActionArgKind::String,
                        },
                        ActionArg {
                            name: "count".to_owned(),
                            description: "Approval count".to_owned(),
                            required: true,
                            suggestions: Vec::new(),
                            kind: ActionArgKind::Integer,
                        },
                    ],
                    children: Vec::new(),
                }],
            }],
        }],
    }
}

fn invoke(action_id: &str, instance_id: u64) -> ActionInvoke {
    ActionInvoke {
        invocation_id: ActionInvocationId::parse("act-1").expect("test identifier must be valid"),
        session_id: SessionId::parse("s1").expect("known-safe SessionId must be valid"),
        extension_name: tau_proto::ExtensionName::parse("std-email")
            .expect("test extension name must satisfy the identifier grammar"),
        instance_id: ExtensionInstanceId::from(instance_id),
        action_id: action_id.to_owned(),
        raw_line: ":email out approve 123 2".to_owned(),
        argv: vec!["123".to_owned(), "2".to_owned()],
        arguments: CborValue::Map(vec![
            (
                CborValue::Text("count".to_owned()),
                CborValue::Integer(2.into()),
            ),
            (
                CborValue::Text("id".to_owned()),
                CborValue::Text("123".to_owned()),
            ),
        ]),
    }
}

#[test]
/// The same action ID can coexist on different extension names and instances.
fn register_schema_routes_invocations_to_owner() {
    let mut registry = ActionRegistry::new();
    let owners = [
        ("std-email", 1, "conn-a"),
        ("other", 1, "conn-b"),
        ("std-email", 2, "conn-c"),
    ];
    for (name, instance, connection) in owners {
        registry
            .register_schema(
                &test_connection_id(connection),
                test_extension_name(name),
                instance.into(),
                schema("email.out.approve"),
            )
            .expect("distinct owner should register");
    }

    for (name, instance, connection) in owners {
        let mut invocation = invoke("email.out.approve", instance);
        invocation.extension_name = test_extension_name(name);
        assert_eq!(
            registry.route_action_invoke(&invocation),
            Ok(test_connection_id(connection))
        );
    }
}

#[test]
/// Named arguments are unordered, but still require unique keys and exact typed
/// values.
fn invocation_named_arguments_ignore_map_order() {
    let mut registry = ActionRegistry::new();
    let connection = test_connection_id("conn-a");
    registry
        .register_schema(
            &connection,
            test_extension_name("std-email"),
            1.into(),
            schema("email.out.approve"),
        )
        .expect("schema should register");

    let mut invocation = invoke("email.out.approve", 1);
    let CborValue::Map(mut entries) = invocation.arguments else {
        panic!("fixture should use a map");
    };
    entries.reverse();
    invocation.arguments = CborValue::Map(entries.clone());
    assert_eq!(registry.route_action_invoke(&invocation), Ok(connection));

    let mut reversed_argv = invocation.clone();
    reversed_argv.argv.reverse();
    assert!(matches!(
        registry.route_action_invoke(&reversed_argv),
        Err(ActionRouteError::InvalidInvocation { .. })
    ));

    for invalid in [
        vec![entries[0].clone(), entries[0].clone()],
        vec![
            entries[0].clone(),
            (CborValue::Text("other".to_owned()), entries[1].1.clone()),
        ],
        vec![
            entries[0].clone(),
            (entries[1].0.clone(), CborValue::Text("2".to_owned())),
        ],
        vec![
            entries[0].clone(),
            (entries[1].0.clone(), CborValue::Integer(3.into())),
        ],
    ] {
        invocation.arguments = CborValue::Map(invalid);
        assert!(matches!(
            registry.route_action_invoke(&invocation),
            Err(ActionRouteError::InvalidInvocation { .. })
        ));
    }
}

#[test]
/// Replacing a schema must remove its old routes so they report no live
/// provider.
fn replacing_schema_removes_old_action_ids_for_connection() {
    let mut registry = ActionRegistry::new();
    registry
        .register_schema(
            &test_connection_id("conn-a"),
            test_extension_name("std-email"),
            1.into(),
            schema("email.old"),
        )
        .expect("old schema should register");
    registry
        .register_schema(
            &test_connection_id("conn-a"),
            test_extension_name("std-email"),
            1.into(),
            schema("email.new"),
        )
        .expect("new schema should register");

    assert!(matches!(
        registry.route_action_invoke(&invoke("email.old", 1)),
        Err(ActionRouteError::NoProvider { .. })
    ));
    assert_eq!(
        registry.route_action_invoke(&invoke("email.new", 1)),
        Ok(tau_proto::ConnectionId::parse("conn-a")
            .expect("test connection id must satisfy the identifier grammar"))
    );
}

#[test]
fn invocation_payload_must_match_owner_schema_parse() {
    let mut registry = ActionRegistry::new();
    registry
        .register_schema(
            &test_connection_id("conn-a"),
            test_extension_name("std-email"),
            1.into(),
            schema("email.out.approve"),
        )
        .expect("schema should register");

    let mut mismatched = invoke("email.out.approve", 1);
    mismatched.raw_line = ":email out approve".to_owned();
    assert!(matches!(
        registry.route_action_invoke(&mismatched),
        Err(ActionRouteError::InvalidInvocation { .. })
    ));

    let mut mismatched = invoke("email.out.approve", 1);
    mismatched.arguments = CborValue::Map(Vec::new());
    assert!(matches!(
        registry.route_action_invoke(&mismatched),
        Err(ActionRouteError::InvalidInvocation { .. })
    ));
}

#[test]
fn duplicate_owner_action_routes_are_rejected_without_replacing_existing_owner() {
    let mut registry = ActionRegistry::new();
    registry
        .register_schema(
            &test_connection_id("conn-a"),
            test_extension_name("std-email"),
            1.into(),
            schema("email.out.approve"),
        )
        .expect("first schema should register");

    let error = registry
        .register_schema(
            &test_connection_id("conn-b"),
            test_extension_name("std-email"),
            1.into(),
            schema("email.out.approve"),
        )
        .expect_err("second owner must not steal route");
    assert!(error.message().contains("action route collision"));
    assert_eq!(
        registry.route_action_invoke(&invoke("email.out.approve", 1)),
        Ok(tau_proto::ConnectionId::parse("conn-a")
            .expect("test connection id must satisfy the identifier grammar"))
    );
}

#[test]
/// Disconnecting an owner must remove its routes rather than failing schema
/// validation later.
fn disconnect_unregisters_actions() {
    let mut registry = ActionRegistry::new();
    registry
        .register_schema(
            &test_connection_id("conn-a"),
            test_extension_name("std-email"),
            1.into(),
            schema("email.out.approve"),
        )
        .expect("schema should register");

    assert!(
        registry
            .unregister_connection(&test_connection_id("conn-a"))
            .is_some()
    );
    assert!(matches!(
        registry.route_action_invoke(&invoke("email.out.approve", 1)),
        Err(ActionRouteError::NoProvider { .. })
    ));
}

#[test]
fn invalid_schema_is_rejected_without_replacing_previous_schema() {
    let mut registry = ActionRegistry::new();
    registry
        .register_schema(
            &test_connection_id("conn-a"),
            test_extension_name("std-email"),
            1.into(),
            schema("email.out.approve"),
        )
        .expect("schema should register");
    let invalid = ActionSchema {
        version: ACTION_SCHEMA_VERSION,
        roots: vec![ActionCommand {
            name: "email".to_owned(),
            description: "missing colon".to_owned(),
            action_id: Some("email.invalid".to_owned()),
            args: Vec::new(),
            children: Vec::new(),
        }],
    };

    assert!(
        registry
            .register_schema(
                &test_connection_id("conn-a"),
                test_extension_name("std-email"),
                1.into(),
                invalid
            )
            .is_err()
    );
    assert_eq!(
        registry.route_action_invoke(&invoke("email.out.approve", 1)),
        Ok(tau_proto::ConnectionId::parse("conn-a")
            .expect("test connection id must satisfy the identifier grammar"))
    );
}

/// Builds a validated extension name used by this test module.
fn test_extension_name(value: impl AsRef<str>) -> tau_proto::ExtensionName {
    tau_proto::ExtensionName::parse(value.as_ref())
        .expect("test extension name must satisfy the identifier grammar")
}

/// Builds a validated connection identifier used by this test module.
fn test_connection_id(value: impl AsRef<str>) -> tau_proto::ConnectionId {
    tau_proto::ConnectionId::parse(value.as_ref())
        .expect("test connection id must satisfy the identifier grammar")
}
