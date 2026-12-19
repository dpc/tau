use super::*;
use crate::extension::ExtensionState;

fn action_schema(action_id: &str) -> tau_actions::ActionSchema {
    tau_actions::ActionSchema {
        version: tau_actions::ACTION_SCHEMA_VERSION,
        roots: vec![tau_actions::ActionCommand {
            name: ":email".to_owned(),
            description: "Email approvals".to_owned(),
            action_id: None,
            args: Vec::new(),
            children: vec![tau_actions::ActionCommand {
                name: "list".to_owned(),
                description: "List approvals".to_owned(),
                action_id: Some(action_id.to_owned()),
                args: Vec::new(),
                children: Vec::new(),
            }],
        }],
    }
}

fn publish_action_schema(h: &mut Harness, source_id: &str, action_id: &str) {
    h.handle_extension_event(
        source_id,
        TestProtocolItem::Event(Event::ActionSchemaDeclared(
            tau_proto::ActionSchemaDeclared {
                schema: action_schema(action_id),
            },
        )),
    )
    .expect("schema publish should be handled");
}

/// Connect a configured Tool peer with explicit Action-provider authority.
fn connect_action_provider(h: &mut Harness, name: &str) -> Arc<Mutex<Vec<RoutedFrame>>> {
    let sink = connect_test_client(h, name, tau_proto::ClientKind::Tool);
    mark_connected_test_extension_configured(h, name, name, tau_proto::ClientKind::Tool);
    let entry = h
        .extensions
        .entries
        .get_mut(name)
        .expect("configured Action provider");
    entry.instance_id = 0.into();
    entry.peer_capabilities = [tau_proto::PeerCapability::ActionProvider]
        .into_iter()
        .collect();
    sink
}

fn action_invoke(invocation_id: &str, extension_name: &str) -> tau_proto::ActionInvoke {
    tau_proto::ActionInvoke {
        invocation_id: test_action_invocation_id(invocation_id),
        session_id: "s1"
            .parse::<tau_proto::SessionId>()
            .expect("known-safe SessionId must be valid"),
        extension_name: crate::test_extension_name(extension_name),
        instance_id: 0.into(),
        action_id: "email.list".to_owned(),
        raw_line: ":email list".to_owned(),
        argv: Vec::new(),
        arguments: CborValue::Map(Vec::new()),
    }
}

fn action_result(invocation_id: &str, text: &str) -> tau_proto::ActionResult {
    tau_proto::ActionResult {
        invocation_id: test_action_invocation_id(invocation_id),
        action_id: "email.list".to_owned(),
        output: tau_proto::ActionOutput::Text {
            text: text.to_owned(),
        },
    }
}

fn subscribe_to_actions(h: &mut Harness, client_id: &str) {
    h.runtime_io
        .bus
        .set_subscriptions(
            &crate::test_connection_id(client_id),
            Vec::new(),
            vec![EventSelector::Prefix("action.".to_owned())],
        )
        .expect("subscribe to action events");
}

fn drain_sink(sink: &Arc<Mutex<Vec<RoutedFrame>>>) {
    sink.lock().expect("sink").clear();
}

#[test]
fn action_schema_publish_is_owner_stamped_and_broadcast() {
    let temp = TempDir::new().expect("temp dir");
    let mut h = quiet_provider_harness(temp.path()).expect("harness");
    let _extension = connect_action_provider(&mut h, "email-ext");
    let ui = connect_test_client(&mut h, "ui", tau_proto::ClientKind::Ui);
    subscribe_to_actions(&mut h, "ui");

    publish_action_schema(&mut h, "email-ext", "email.list");

    let events = ui.lock().expect("ui sink");
    let routed = events
        .iter()
        .find(|routed| {
            matches!(
                peel_inner_event(&routed.frame),
                Some(Event::ActionSchemaPublished(_))
            )
        })
        .expect("schema event should be delivered");
    assert_eq!(
        routed.source_id.as_deref(),
        Some(crate::harness::harness_connection_id().as_str())
    );
    match peel_inner_event(&routed.frame) {
        Some(Event::ActionSchemaPublished(published)) => {
            assert_eq!(
                published.extension_name,
                tau_proto::ExtensionName::parse("email-ext")
                    .expect("test extension name must satisfy the identifier grammar")
            );
            assert_eq!(
                published.instance_id,
                tau_proto::ExtensionInstanceId::from(0)
            );
            assert_eq!(
                published
                    .schema
                    .executable_action_ids()
                    .expect("schema should be valid"),
                vec!["email.list".to_owned()]
            );
        }
        _ => unreachable!("matched above"),
    }
    assert!(
        h.tool_routing
            .action_registry
            .has_schema_for_connection(&crate::test_connection_id("email-ext"))
    );
    let declaration_index = events
        .iter()
        .position(|routed| {
            matches!(
                peel_inner_event(&routed.frame),
                Some(Event::ActionSchemaDeclared(_))
            )
        })
        .expect("peer declaration must commit and broadcast");
    let canonical_index = events
        .iter()
        .position(|routed| {
            matches!(
                peel_inner_event(&routed.frame),
                Some(Event::ActionSchemaPublished(_))
            )
        })
        .expect("canonical schema must publish");
    assert!(declaration_index < canonical_index);
}

/// Ensures kind alone cannot grant Action authority without the explicit
/// capability.
#[test]
fn action_schema_declaration_requires_action_provider_capability() {
    let temp = TempDir::new().expect("temp dir");
    let mut h = quiet_provider_harness(temp.path()).expect("harness");
    let _extension = connect_ready_configured_extension(
        &mut h,
        "plain-tool",
        "plain-tool",
        tau_proto::ClientKind::Tool,
    );
    let ui = connect_test_client(&mut h, "ui", tau_proto::ClientKind::Ui);
    subscribe_to_actions(&mut h, "ui");

    publish_action_schema(&mut h, "plain-tool", "email.list");

    assert!(
        !h.tool_routing
            .action_registry
            .has_schema_for_connection(&crate::test_connection_id("plain-tool"))
    );
    assert!(ui.lock().expect("ui sink").is_empty());
}

/// Ensures complete snapshots replace atomically, empty snapshots withdraw, and
/// identical declarations do not republish canonical state.
#[test]
fn action_schema_snapshots_replace_withdraw_and_deduplicate() {
    let temp = TempDir::new().expect("temp dir");
    let mut h = quiet_provider_harness(temp.path()).expect("harness");
    let _extension = connect_action_provider(&mut h, "email-ext");
    let ui = connect_test_client(&mut h, "ui", tau_proto::ClientKind::Ui);
    subscribe_to_actions(&mut h, "ui");

    publish_action_schema(&mut h, "email-ext", "email.list");
    publish_action_schema(&mut h, "email-ext", "email.list");
    let canonical_count = ui
        .lock()
        .expect("ui sink")
        .iter()
        .filter(|routed| {
            matches!(
                peel_inner_event(&routed.frame),
                Some(Event::ActionSchemaPublished(_))
            )
        })
        .count();
    assert_eq!(canonical_count, 1);

    h.handle_extension_event(
        "email-ext",
        TestProtocolItem::Event(Event::ActionSchemaDeclared(
            tau_proto::ActionSchemaDeclared {
                schema: tau_actions::ActionSchema {
                    version: tau_actions::ACTION_SCHEMA_VERSION,
                    roots: Vec::new(),
                },
            },
        )),
    )
    .expect("empty snapshot should withdraw Actions");

    assert!(
        h.tool_routing
            .action_registry
            .schema_for_connection(&crate::test_connection_id("email-ext"))
            .is_some_and(|snapshot| snapshot.schema.roots.is_empty())
    );
    assert!(
        h.tool_routing
            .action_registry
            .route_action_invoke(&action_invoke("withdrawn", "email-ext"))
            .is_err()
    );
}

/// Ensures dropping a parked startup Action snapshot releases its activation
/// reservation and lets the extension become ready without publishing state.
#[test]
fn dropped_startup_action_schema_releases_activation_reservation() {
    let temp = TempDir::new().expect("temp dir");
    let mut h = quiet_provider_harness(temp.path()).expect("harness");
    let _extension = connect_action_provider(&mut h, "email-ext");
    h.extensions
        .entries
        .get_mut("email-ext")
        .expect("Action provider")
        .state = ExtensionState::Handshaking;
    let _interceptor = connect_test_client(&mut h, "interceptor", tau_proto::ClientKind::Tool);
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::ACTION_SCHEMA_DECLARED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");
    publish_action_schema(&mut h, "email-ext", "email.list");
    h.handle_extension_message(
        &crate::test_connection_id("email-ext"),
        TestMessage::Ready(Default::default()),
    )
    .expect("Ready waits for parked declaration");

    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Drop,
        })),
    )
    .expect("drop startup declaration");

    assert_eq!(
        h.extensions.entries["email-ext"].state,
        ExtensionState::Ready
    );
    assert!(
        !h.extensions
            .pending_action_schema_declarations
            .contains_key("email-ext")
    );
    assert!(
        !h.tool_routing
            .action_registry
            .has_schema_for_connection(&crate::test_connection_id("email-ext"))
    );
}

/// Ensures interception replacement bytes are recharged and an oversized
/// startup Action snapshot fails closed without wedging its reservation.
#[test]
fn oversized_startup_action_schema_replacement_releases_reservation() {
    let temp = TempDir::new().expect("temp dir");
    let mut h = quiet_provider_harness(temp.path()).expect("harness");
    h.extensions.initial_tool_preflight_complete = false;
    let _extension = connect_action_provider(&mut h, "email-ext");
    h.extensions
        .entries
        .get_mut("email-ext")
        .expect("Action provider")
        .state = ExtensionState::Handshaking;
    let _interceptor = connect_test_client(&mut h, "interceptor", tau_proto::ClientKind::Tool);
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::ACTION_SCHEMA_DECLARED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");
    publish_action_schema(&mut h, "email-ext", "email.list");
    let mut replacement = action_schema("email.list");
    replacement.roots[0].description = "x".repeat(crate::harness::MAX_EXTENSION_ACTIVATION_BYTES);

    let error = h
        .handle_extension_event(
            "interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(Some(Box::new(Event::ActionSchemaDeclared(
                    tau_proto::ActionSchemaDeclared {
                        schema: replacement,
                    },
                )))),
            })),
        )
        .expect_err("oversized replacement must fail required startup");

    assert!(error.to_string().contains("activation staging exceeds"));
    assert!(
        !h.extensions
            .pending_action_schema_declarations
            .contains_key("email-ext")
    );
    let stage = &h.extensions.activation_staging["email-ext"];
    assert_eq!(stage.retained_message_count, 0);
    assert_eq!(stage.retained_message_bytes, 0);
}

#[test]
fn action_schema_replays_to_late_action_subscriber() {
    let temp = TempDir::new().expect("temp dir");
    let mut h = quiet_provider_harness(temp.path()).expect("harness");
    let _extension = connect_action_provider(&mut h, "email-ext");
    publish_action_schema(&mut h, "email-ext", "email.list");
    let late_ui = connect_test_client(&mut h, "late-ui", tau_proto::ClientKind::Ui);

    h.replay_harness_notice(
        &crate::test_connection_id("late-ui"),
        &[EventSelector::Prefix("action.".to_owned())],
    );

    let events = late_ui.lock().expect("late ui sink");
    let replayed = events
        .iter()
        .find(|routed| {
            matches!(
                peel_inner_event(&routed.frame),
                Some(Event::ActionSchemaPublished(published))
                    if published.extension_name.as_str() == "email-ext"
            )
        })
        .expect("late subscriber must receive current Action schema");
    assert_eq!(
        replayed.source_id.as_deref(),
        Some(crate::harness::harness_connection_id().as_str())
    );
}

#[test]
fn action_invoke_routes_to_owner_and_result_returns_only_to_requester() {
    let temp = TempDir::new().expect("temp dir");
    let mut h = quiet_provider_harness(temp.path()).expect("harness");
    let extension = connect_action_provider(&mut h, "email-ext");
    let _spoof = connect_test_client(&mut h, "spoof-ext", tau_proto::ClientKind::Tool);
    let ui = connect_test_client(&mut h, "ui", tau_proto::ClientKind::Ui);
    let other_ui = connect_test_client(&mut h, "other-ui", tau_proto::ClientKind::Ui);
    subscribe_to_actions(&mut h, "other-ui");
    publish_action_schema(&mut h, "email-ext", "email.list");
    drain_sink(&extension);
    drain_sink(&ui);
    drain_sink(&other_ui);

    h.handle_client_event_inner(
        &crate::test_connection_id("ui"),
        Event::ActionInvoke(action_invoke("action-1", "email-ext")),
    )
    .expect("invoke should be handled");

    let extension_events = extension.lock().expect("extension sink");
    let routed_invoke = extension_events
        .iter()
        .find(|routed| {
            matches!(
                peel_inner_event(&routed.frame),
                Some(Event::ActionInvoke(_))
            )
        })
        .expect("invoke should be sent to owner");
    assert_eq!(routed_invoke.source_id.as_deref(), Some("ui"));
    drop(extension_events);

    h.handle_extension_event(
        "spoof-ext",
        TestProtocolItem::Event(Event::ActionResultReported(action_result(
            "action-1", "spoofed",
        ))),
    )
    .expect("spoofed result should be handled and discarded");
    assert!(ui.lock().expect("ui sink").is_empty());

    h.handle_extension_event(
        "email-ext",
        TestProtocolItem::Event(Event::ActionResultReported(action_result("action-1", "ok"))),
    )
    .expect("result should be handled");

    let ui_events = ui.lock().expect("ui sink");
    let canonical_result = ui_events
        .iter()
        .find(|routed| {
            matches!(
                peel_inner_event(&routed.frame),
                Some(Event::ActionResult(result))
                    if result.invocation_id.as_str() == "action-1"
            )
        })
        .expect("requester must receive canonical result");
    assert_eq!(
        canonical_result.source_id.as_deref(),
        Some(crate::harness::harness_connection_id().as_str())
    );
    let observer_events = other_ui.lock().expect("other ui sink");
    assert!(observer_events.iter().any(|routed| matches!(
        peel_inner_event(&routed.frame),
        Some(Event::ActionResultReported(result))
            if result.invocation_id.as_str() == "action-1"
    )));
    assert!(!observer_events.iter().any(|routed| matches!(
        peel_inner_event(&routed.frame),
        Some(Event::ActionResult(result))
            if result.invocation_id.as_str() == "action-1"
    )));
}

/// Even an all-action subscriber sees no private report. A wrong owner
/// cannot consume the real invocation, and duplicate replies have no effect.
#[test]
fn private_action_result_consumes_only_the_requesters_matching_invocation() {
    let temp = TempDir::new().expect("temp dir");
    let mut h = quiet_provider_harness(temp.path()).expect("harness");
    let _owner = connect_action_provider(&mut h, "owner");
    let _other = connect_action_provider(&mut h, "other");
    let requester = connect_test_client(&mut h, "ui", tau_proto::ClientKind::Ui);
    let observer = connect_test_client(&mut h, "observer", tau_proto::ClientKind::Ui);
    subscribe_to_actions(&mut h, "observer");
    publish_action_schema(&mut h, "owner", "email.list");
    drain_sink(&observer);
    drain_sink(&requester);
    h.handle_client_event_inner(
        &crate::test_connection_id("ui"),
        Event::ActionInvoke(action_invoke("private-1", "owner")),
    )
    .expect("invoke");

    for (source, text) in [
        ("other", "wrong owner"),
        ("owner", "secret-ticket"),
        ("owner", "duplicate"),
    ] {
        let reply = HarnessInputMessage::PrivateActionResult(action_result("private-1", text));
        assert!(!format!("{reply:?}").contains(text));
        h.handle_extension_message(&crate::test_connection_id(source), reply)
            .expect("private result");
    }
    let frames = requester.lock().expect("requester");
    assert_eq!(frames.len(), 1);
    assert!(
        matches!(peel_inner_event(&frames[0].frame), Some(Event::ActionResult(result)) if result == &action_result("private-1", "secret-ticket"))
    );
    assert!(observer.lock().expect("observer").is_empty());
}

/// A dedicated cross-harness peer has a positive RPC allowlist, so generic
/// emission cannot fall through to either UI state changes or Action routing.
#[test]
fn external_message_peer_cannot_reach_ui_or_action_handlers() {
    let temp = TempDir::new().expect("temp dir");
    let mut h = quiet_provider_harness(temp.path()).expect("harness");
    let extension = connect_action_provider(&mut h, "email-ext");
    publish_action_schema(&mut h, "email-ext", "email.list");
    drain_sink(&extension);
    let _external =
        connect_test_client(&mut h, "external-message", tau_proto::ClientKind::External);
    let external_id = crate::test_connection_id("external-message");
    h.handle_client_message(
        &external_id,
        tau_proto::HarnessInputMessage::Hello(tau_proto::Hello {
            declaration_inspection: false,
            build_identity: None,
            protocol_version: tau_proto::PROTOCOL_VERSION,
            client_name: crate::test_extension_name(
                crate::harness::EXTERNAL_AGENT_MESSAGE_CLIENT_NAME,
            ),
            client_kind: tau_proto::ClientKind::External,
            expected_session_id: None,
            capabilities: Default::default(),
        }),
    )
    .expect("dedicated peer hello");
    let selected_role = h.config.selected_role.clone();

    for event in [
        Event::UiRoleSelect(tau_proto::UiRoleSelect {
            role: "engineer-senior".to_owned(),
        }),
        Event::ActionInvoke(action_invoke("external-action", "email-ext")),
    ] {
        h.handle_client_message(
            &external_id,
            tau_proto::HarnessInputMessage::Emit(tau_proto::Emit {
                event: Box::new(event),
                persist: false,
            }),
        )
        .expect("denied generic emission");
    }

    assert_eq!(h.config.selected_role, selected_role);
    assert!(extension.lock().expect("extension sink").is_empty());
}

#[test]
fn duplicate_action_invocation_id_cannot_steal_result_routing() {
    let temp = TempDir::new().expect("temp dir");
    let mut h = quiet_provider_harness(temp.path()).expect("harness");
    let extension = connect_action_provider(&mut h, "email-ext");
    let ui = connect_test_client(&mut h, "ui", tau_proto::ClientKind::Ui);
    let other_ui = connect_test_client(&mut h, "other-ui", tau_proto::ClientKind::Ui);
    publish_action_schema(&mut h, "email-ext", "email.list");
    drain_sink(&extension);
    drain_sink(&ui);
    drain_sink(&other_ui);

    h.handle_client_event_inner(
        &crate::test_connection_id("ui"),
        Event::ActionInvoke(action_invoke("shared-action", "email-ext")),
    )
    .expect("first invoke should be handled");
    h.handle_client_event_inner(
        &crate::test_connection_id("other-ui"),
        Event::ActionInvoke(action_invoke("shared-action", "email-ext")),
    )
    .expect("duplicate invoke should be rejected");

    let extension_events = extension.lock().expect("extension sink");
    assert_eq!(
        extension_events
            .iter()
            .filter(|routed| matches!(
                peel_inner_event(&routed.frame),
                Some(Event::ActionInvoke(_))
            ))
            .count(),
        1,
        "duplicate invocation id must not be forwarded to the provider"
    );
    drop(extension_events);
    let other_events = other_ui.lock().expect("other ui sink");
    assert!(other_events.iter().any(|routed| matches!(
        peel_inner_event(&routed.frame),
        Some(Event::ActionError(error))
            if error.invocation_id.as_str() == "shared-action"
                && error.message.contains("duplicate")
    )));
    drop(other_events);
    drain_sink(&ui);
    drain_sink(&other_ui);

    h.handle_extension_event(
        "email-ext",
        TestProtocolItem::Event(Event::ActionResultReported(action_result(
            "shared-action",
            "ok",
        ))),
    )
    .expect("original result should be handled");

    let ui_events = ui.lock().expect("ui sink");
    assert!(ui_events.iter().any(|routed| matches!(
        peel_inner_event(&routed.frame),
        Some(Event::ActionResult(result)) if result.invocation_id.as_str() == "shared-action"
    )));
    drop(ui_events);
    assert!(other_ui.lock().expect("other ui sink").is_empty());

    drain_sink(&extension);
    drain_sink(&ui);
    h.handle_client_event_inner(
        &crate::test_connection_id("ui"),
        Event::ActionInvoke(action_invoke("shared-action", "email-ext")),
    )
    .expect("completed invocation id reuse should be rejected");
    assert!(extension.lock().expect("extension sink").is_empty());
    assert!(ui.lock().expect("ui sink").iter().any(|routed| matches!(
        peel_inner_event(&routed.frame),
        Some(Event::ActionError(error))
            if error.invocation_id.as_str() == "shared-action"
                && error.message.contains("duplicate")
    )));
}

#[test]
fn action_invoke_rejects_non_ui_source_wrong_session_and_invalid_arguments() {
    let temp = TempDir::new().expect("temp dir");
    let mut h = quiet_provider_harness(temp.path()).expect("harness");
    let extension = connect_action_provider(&mut h, "email-ext");
    let tool_client = connect_test_client(&mut h, "tool-client", tau_proto::ClientKind::Tool);
    let ui = connect_test_client(&mut h, "ui", tau_proto::ClientKind::Ui);
    publish_action_schema(&mut h, "email-ext", "email.list");
    drain_sink(&extension);
    drain_sink(&tool_client);
    drain_sink(&ui);

    h.handle_client_event_inner(
        &crate::test_connection_id("tool-client"),
        Event::ActionInvoke(action_invoke("tool-action", "email-ext")),
    )
    .expect("non-ui invoke should be handled as rejection");
    assert!(tool_client.lock().expect("tool sink").iter().any(|routed| matches!(
        peel_inner_event(&routed.frame),
        Some(Event::ActionError(error))
            if error.invocation_id.as_str() == "tool-action" && error.message.contains("only UI")
    )));
    assert!(extension.lock().expect("extension sink").is_empty());

    let mut wrong_session = action_invoke("wrong-session", "email-ext");
    wrong_session.session_id = "other-session"
        .parse::<tau_proto::SessionId>()
        .expect("known-safe SessionId must be valid");
    h.handle_client_event_inner(
        &crate::test_connection_id("ui"),
        Event::ActionInvoke(wrong_session),
    )
    .expect("wrong-session invoke should be handled as rejection");
    assert!(ui.lock().expect("ui sink").iter().any(|routed| matches!(
        peel_inner_event(&routed.frame),
        Some(Event::ActionError(error))
            if error.invocation_id.as_str() == "wrong-session"
                && error.message.contains("current session")
    )));
    assert!(extension.lock().expect("extension sink").is_empty());
    drain_sink(&ui);

    let mut invalid = action_invoke("bad-args", "email-ext");
    invalid.raw_line = ":email list unexpected".to_owned();
    invalid.argv = vec!["unexpected".to_owned()];
    h.handle_client_event_inner(
        &crate::test_connection_id("ui"),
        Event::ActionInvoke(invalid),
    )
    .expect("invalid invoke should be handled as rejection");
    assert!(ui.lock().expect("ui sink").iter().any(|routed| matches!(
        peel_inner_event(&routed.frame),
        Some(Event::ActionError(error))
            if error.invocation_id.as_str() == "bad-args"
                && error.message.contains("invalid action invocation")
    )));
    assert!(extension.lock().expect("extension sink").is_empty());
}

#[test]
fn action_provider_disconnect_unregisters_and_fails_pending_invocations() {
    let temp = TempDir::new().expect("temp dir");
    let mut h = quiet_provider_harness(temp.path()).expect("harness");
    let extension = connect_action_provider(&mut h, "email-ext");
    let ui = connect_test_client(&mut h, "ui", tau_proto::ClientKind::Ui);
    publish_action_schema(&mut h, "email-ext", "email.list");
    drain_sink(&extension);
    drain_sink(&ui);

    h.handle_client_event_inner(
        &crate::test_connection_id("ui"),
        Event::ActionInvoke(action_invoke("action-2", "email-ext")),
    )
    .expect("invoke should be handled");
    drain_sink(&ui);

    h.handle_disconnect(&crate::test_connection_id("email-ext"));

    assert!(
        !h.tool_routing
            .action_registry
            .has_schema_for_connection(&crate::test_connection_id("email-ext"))
    );
    let ui_events = ui.lock().expect("ui sink");
    assert!(ui_events.iter().any(|routed| matches!(
        peel_inner_event(&routed.frame),
        Some(Event::ActionError(error))
            if error.invocation_id.as_str() == "action-2"
    )));
}

/// Builds a validated action invocation id used by this test module.
fn test_action_invocation_id(value: impl AsRef<str>) -> tau_proto::ActionInvocationId {
    tau_proto::ActionInvocationId::parse(value.as_ref())
        .expect("test identifier must satisfy its grammar")
}

fn action_error(action_id: &str) -> tau_proto::ActionError {
    tau_proto::ActionError {
        invocation_id: test_action_invocation_id("action-1"),
        action_id: action_id.to_owned(),
        message: "failed".to_owned(),
        details: None,
    }
}

#[test]
fn action_events_are_never_semantically_persisted() {
    use crate::harness::semantic_event_router::should_persist_event;

    let invoke = action_invoke("action-1", "owner");
    let result = action_result("action-1", "ok");
    let error = action_error("email.list");
    for event in [
        Event::ActionSchemaDeclared(tau_proto::ActionSchemaDeclared {
            schema: action_schema("email.list"),
        }),
        Event::ActionSchemaPublished(tau_proto::ActionSchemaPublished {
            extension_name: invoke.extension_name.clone(),
            instance_id: invoke.instance_id,
            schema: action_schema("email.list"),
        }),
        Event::ActionInvoke(invoke),
        Event::ActionResultReported(result.clone()),
        Event::ActionResult(result),
        Event::ActionErrorReported(error.clone()),
        Event::ActionError(error),
    ] {
        assert!(!event.defaults_to_persist(), "{event:?}");
        assert!(!should_persist_event(&event, false), "{event:?}");
        assert!(!should_persist_event(&event, true), "{event:?}");
    }
}

type ActionSink = Arc<Mutex<Vec<RoutedFrame>>>;

struct ActionClients {
    /// Configured provider receiving the original invoke.
    owner: ActionSink,
    /// UI with exclusive access to canonical outcomes.
    requester: ActionSink,
    /// Independent subscriber to all public action events.
    observer: ActionSink,
}

fn events(sink: &ActionSink) -> Vec<Event> {
    sink.lock()
        .expect("sink")
        .iter()
        .filter_map(|frame| peel_inner_event(&frame.frame).cloned())
        .collect()
}

fn begin_action(h: &mut Harness) -> ActionClients {
    let owner = connect_action_provider(h, "owner");
    let requester = connect_test_client(h, "ui", tau_proto::ClientKind::Ui);
    let observer = connect_test_client(h, "observer", tau_proto::ClientKind::Ui);
    subscribe_to_actions(h, "observer");
    publish_action_schema(h, "owner", "email.list");
    drain_sink(&observer);
    drain_sink(&requester);
    drain_sink(&owner);
    let invoke = Event::ActionInvoke(action_invoke("action-1", "owner"));
    h.handle_client_event_inner(&crate::test_connection_id("ui"), invoke.clone())
        .expect("invoke");
    assert_eq!(events(&owner), [invoke]);
    drain_sink(&owner);
    ActionClients {
        owner,
        requester,
        observer,
    }
}

fn park_result(h: &mut Harness, interceptor: &str) -> Event {
    h.handle_extension_event(
        interceptor,
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::ACTION_RESULT_REPORTED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");
    let report = Event::ActionResultReported(action_result("action-1", "public"));
    h.handle_extension_event("owner", TestProtocolItem::Event(report.clone()))
        .expect("report");
    assert!(h.runtime_io.publication.pending_intercept.is_some());
    report
}

fn pass_result(h: &mut Harness) {
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("pass result");
}

#[test]
fn matching_private_result_wins_while_public_report_is_parked() {
    let temp = TempDir::new().expect("temp dir");
    let mut h = quiet_provider_harness(temp.path()).expect("harness");
    let clients = begin_action(&mut h);
    let _interceptor = connect_test_client(&mut h, "interceptor", tau_proto::ClientKind::Tool);
    let report = park_result(&mut h, "interceptor");
    let owner = crate::test_connection_id("owner");
    let mut wrong = action_result("action-1", "wrong");
    wrong.action_id = "email.delete".to_owned();
    h.handle_extension_message(&owner, HarnessInputMessage::PrivateActionResult(wrong))
        .expect("wrong action");
    assert!(events(&clients.requester).is_empty());
    assert!(
        h.ui_runtime
            .pending_action_invocations
            .contains_key(&test_action_invocation_id("action-1"))
    );

    let private = action_result("action-1", "secret");
    h.handle_extension_message(
        &owner,
        HarnessInputMessage::PrivateActionResult(private.clone()),
    )
    .expect("matching action");
    let expected = [Event::ActionResult(private)];
    assert_eq!(events(&clients.requester), expected);
    assert!(clients.observer.lock().expect("observer").is_empty());

    pass_result(&mut h);
    assert_eq!(events(&clients.observer), [report]);
    assert_eq!(events(&clients.requester), expected);
}

#[test]
fn disconnecting_self_interceptor_cannot_settle_its_parked_result() {
    let temp = TempDir::new().expect("temp dir");
    let mut h = quiet_provider_harness(temp.path()).expect("harness");
    let clients = begin_action(&mut h);
    let report = park_result(&mut h, "owner");
    assert!(events(&clients.observer).is_empty());
    h.handle_disconnect(&crate::test_connection_id("owner"));

    assert_eq!(events(&clients.observer), [report]);
    assert!(
        matches!(events(&clients.requester).as_slice(), [Event::ActionError(error)]
        if error.invocation_id.as_str() == "action-1" && error.message.contains("disconnected"))
    );
}

#[test]
fn requester_disconnect_tombstones_invoke_before_parked_result_commits() {
    let temp = TempDir::new().expect("temp dir");
    let mut h = quiet_provider_harness(temp.path()).expect("harness");
    let clients = begin_action(&mut h);
    let _interceptor = connect_test_client(&mut h, "interceptor", tau_proto::ClientKind::Tool);
    let report = park_result(&mut h, "interceptor");
    h.handle_disconnect(&crate::test_connection_id("ui"));
    let id = test_action_invocation_id("action-1");
    assert!(!h.ui_runtime.pending_action_invocations.contains_key(&id));
    assert!(h.ui_runtime.completed_action_invocations.contains(&id));

    let fresh = connect_test_client(&mut h, "fresh", tau_proto::ClientKind::Ui);
    h.handle_client_event_inner(
        &crate::test_connection_id("fresh"),
        Event::ActionInvoke(action_invoke("action-1", "owner")),
    )
    .expect("reuse");
    let rejection = events(&fresh);
    assert!(matches!(rejection.as_slice(), [Event::ActionError(error)]
        if error.invocation_id.as_str() == "action-1" && error.message.contains("duplicate")));
    assert!(events(&clients.owner).is_empty());
    assert!(events(&clients.observer).is_empty());

    pass_result(&mut h);
    assert_eq!(events(&clients.observer), [report]);
    assert!(events(&clients.requester).is_empty());
    assert_eq!(events(&fresh), rejection);
}

#[test]
fn public_error_requires_matching_action_before_consuming_invocation() {
    let temp = TempDir::new().expect("temp dir");
    let mut h = quiet_provider_harness(temp.path()).expect("harness");
    let clients = begin_action(&mut h);
    let id = test_action_invocation_id("action-1");
    let wrong = Event::ActionErrorReported(action_error("email.delete"));
    h.handle_extension_event("owner", TestProtocolItem::Event(wrong.clone()))
        .expect("wrong action");
    assert_eq!(
        events(&clients.observer).as_slice(),
        std::slice::from_ref(&wrong)
    );
    assert!(events(&clients.requester).is_empty());
    assert!(h.ui_runtime.pending_action_invocations.contains_key(&id));

    let error = action_error("email.list");
    let matching = Event::ActionErrorReported(error.clone());
    h.handle_extension_event("owner", TestProtocolItem::Event(matching.clone()))
        .expect("matching action");
    assert_eq!(events(&clients.observer), [wrong, matching]);
    assert_eq!(events(&clients.requester), [Event::ActionError(error)]);
    assert!(!h.ui_runtime.pending_action_invocations.contains_key(&id));
    assert!(h.ui_runtime.completed_action_invocations.contains(&id));
}
