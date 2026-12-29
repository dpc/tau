use super::*;
use crate::harness::tests::dispatch::{final_tool_result, shared_test_tool_spec};
use crate::{event_log as path_crate_event_log, extension as path_crate_extension};

/// Internal fixture that immediately backgrounds its routed call.
struct PeerBackgroundTool;

impl crate::InternalToolHandler for PeerBackgroundTool {
    fn tool_specs(&self) -> Vec<tau_proto::ToolSpec> {
        vec![tau_proto::ToolSpec {
            exec_signature: None,
            cancellable: false,
            provider_scope: None,
            name: tau_proto::ToolName::new("peer_background"),
            model_visible_name: None,
            description: Some("peer background fixture".to_owned()),
            parameters: Some(serde_json::json!({"type":"object"})),
            format: None,
            tool_type: tau_proto::ToolType::Function,
            tags: Vec::new(),
            enabled_by_default: true,
            background_support: Some(tau_proto::BackgroundSupport::Instant),
            examples: Vec::new(),
        }]
    }

    fn handles(&self, internal_tool_name: &tau_proto::ToolName) -> bool {
        internal_tool_name.as_str() == "peer_background"
    }

    fn handle_event(
        &self,
        host: &mut crate::InternalToolHost<'_>,
        event: &Event,
    ) -> Result<(), HarnessError> {
        let Event::ToolStarted(started) = event else {
            return Ok(());
        };
        let Some((_cid, call, _visible_name)) = host.internal_started_call(started) else {
            return Ok(());
        };
        if call.name.as_str() == "peer_background" {
            host.background_tool_call(
                &call.id,
                CborValue::Text("running in background".to_owned()),
            );
        }
        Ok(())
    }
}

/// Construct non-default extension-originated correlation metadata.
fn extension_originator() -> tau_proto::PromptOriginator {
    tau_proto::PromptOriginator::Extension {
        name: tau_proto::ExtensionName::parse("request-origin")
            .expect("test extension name must satisfy the identifier grammar"),
        query_id: "query-7".to_owned(),
    }
}

/// Construct one peer request with observable correlation metadata.
fn request(call_id: &str, tool_name: &str, agent_id: tau_proto::AgentId) -> Event {
    Event::ToolRequest(tau_proto::ToolRequest {
        call_id: call_id.into(),
        tool_name: tau_proto::ToolName::new(tool_name),
        tool_type: tau_proto::ToolType::Function,
        arguments: CborValue::Map(vec![(
            CborValue::Text("value".to_owned()),
            CborValue::Integer(7.into()),
        )]),
        agent_id,
        originator: extension_originator(),
    })
}

/// Register one routable extension tool through the canonical declaration flow.
fn register_tool(harness: &mut Harness, source: &str, name: &str) {
    register_scoped_tool(harness, source, name, None);
}

fn register_scoped_tool(
    harness: &mut Harness,
    source: &str,
    name: &str,
    provider_scope: Option<tau_proto::ProviderName>,
) {
    harness
        .handle_extension_event(
            source,
            TestProtocolItem::Event(Event::ToolRegistrationDeclared(
                tau_proto::ToolRegistrationDeclared {
                    tool: tau_proto::ToolSpec {
                        exec_signature: None,
                        cancellable: false,
                        provider_scope,
                        name: tau_proto::ToolName::new(name),
                        model_visible_name: None,
                        description: Some("request test tool".to_owned()),
                        parameters: None,
                        format: None,
                        tool_type: tau_proto::ToolType::Function,
                        tags: Vec::new(),
                        enabled_by_default: true,
                        background_support: None,
                        examples: Vec::new(),
                    },
                    tool_group: None,
                    prompt_fragment: None,
                },
            )),
        )
        .expect("register test tool");
}

/// Collect the request-routing family for one call in runtime sequence order.
fn committed_request_family(
    harness: &Harness,
    call_id: &str,
) -> Vec<(Option<tau_proto::ConnectionId>, Event)> {
    let mut events = Vec::new();
    let mut seq = path_crate_event_log::EventLogSeq::new(0);
    while let Some(entry) = harness.runtime_io.event_log.get_next_from(seq) {
        seq = entry.seq.next();
        let matches = match &entry.event {
            Event::ToolRequest(event) => event.call_id.as_str() == call_id,
            Event::ToolStarted(event) => event.call_id.as_str() == call_id,
            Event::ToolRejected(event) => event.call_id.as_str() == call_id,
            Event::ToolResult(event) | Event::ProviderToolResult(event) => {
                event.call_id.as_str() == call_id
            }
            Event::ToolError(event) | Event::ProviderToolError(event) => {
                event.call_id.as_str() == call_id
            }
            Event::ToolCancelled(event) => event.call_id.as_str() == call_id,
            _ => false,
        };
        if matches {
            events.push((entry.source, entry.event));
        }
    }
    events
}

pub(super) fn intercept_start(h: &mut Harness) -> Arc<Mutex<Vec<RoutedFrame>>> {
    let sink = connect_test_tool(h, "start-interceptor");
    h.handle_extension_event(
        "start-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![
                EventSelector::Exact(tau_proto::EventName::TOOL_STARTED),
                EventSelector::Exact(tau_proto::EventName::TOOL_CANCEL_REQUEST),
                EventSelector::Exact(tau_proto::EventName::PROVIDER_TOOL_ERROR),
            ],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept start and rejection");
    sink
}

pub(super) fn reply_start(h: &mut Harness, action: InterceptAction) {
    h.handle_extension_event(
        "start-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply { action })),
    )
    .expect("resolve interception");
}

/// Suppression leaves no producer to finish the call. Both transcript and
/// ownerless starts retain their accounting until the error commits.
#[test]
fn dropped_ordinary_start_settles_after_provider_error() {
    use crate::harness::tests::dispatch::{provider_tool_response, tool_error};

    for (native, name) in [(true, "slow"), (false, "slow"), (false, "skill")] {
        let tmp = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(tmp.path()).expect("harness");
        let cid = ensure_test_user_agent(&mut h);
        let id = durable_agent_id_for_conversation(&h, &cid);
        connect_ready_configured_extension(
            &mut h,
            "owner",
            "configured-owner",
            tau_proto::ClientKind::Tool,
        );
        register_tool(&mut h, "owner", "slow");
        let sink = intercept_start(&mut h);
        let call = "dropped-start";
        if native {
            h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("call slow".to_owned()))
                .expect("dispatch");
            let prompt = read_nth_prompt_created(&h, 0);
            h.handle_provider_response_finished(provider_tool_response(
                &prompt,
                call,
                name,
                CborValue::Map(vec![]),
            ))
            .expect("model call");
        } else {
            h.handle_extension_event("owner", TestProtocolItem::Event(request(call, name, id)))
                .expect("peer call");
        }
        assert!(matches!(
            intercepted_payload(&sink).0,
            Event::ToolStarted(_)
        ));
        sink.lock().expect("start sink").clear();
        reply_start(&mut h, InterceptAction::Drop);
        assert!(
            matches!(intercepted_payload(&sink).0, Event::ProviderToolError(error)
                if error.call_id.as_str() == call)
        );
        let rt = &h.tool_routing.tool_runtime;
        assert!(rt.pending_tools.contains_key(call));
        assert_eq!(rt.pending_tool_providers.contains_key(call), name == "slow");
        assert!(!rt.tombstones.completed_calls.contains(call));
        assert_eq!(
            h.agent_runtime.agent_registry.agents[&cid]
                .execution
                .tools_in_flight,
            1
        );
        assert!(
            committed_request_family(&h, call)
                .iter()
                .all(|(_, e)| matches!(e, Event::ToolRequest(_)))
        );
        if native {
            reject_semantic_admissions(&h, 1000);
        }
        reply_start(&mut h, InterceptAction::Pass(None));
        if native {
            assert!(
                h.tool_routing
                    .tool_runtime
                    .retained_terminals
                    .contains_key(call)
            );
            assert!(h.tool_routing.tool_runtime.pending_tools.contains_key(call));
            super::tool_terminal::recover_terminal_capacity(&mut h);
            assert!(h.tool_routing.tool_runtime.retained_terminals.is_empty());
        }
        let rt = &h.tool_routing.tool_runtime;
        assert!(!rt.pending_tools.contains_key(call));
        assert!(!rt.pending_tool_providers.contains_key(call));
        assert!(!rt.peer_internal_tool_agents.contains_key(call));
        assert!(!rt.tool_agents.contains_key(call));
        assert!(rt.tombstones.completed_calls.contains(call));
        assert_eq!(
            h.agent_runtime.agent_registry.agents[&cid]
                .execution
                .tools_in_flight,
            0
        );
        if name == "slow" {
            h.handle_extension_event(
                "owner",
                TestProtocolItem::Event(Event::ToolErrorReported(tool_error(call, name, "late"))),
            )
            .expect("late report");
        }
        let family = committed_request_family(&h, call);
        assert!(
            matches!(family.as_slice(), [
                ..,
                (Some(source), Event::ProviderToolError(provider)),
                (Some(derived), Event::ToolError(error))
            ] if source == HARNESS_CONNECTION_ID && derived == source
                && provider.tool_name.as_str() == name && error.tool_name == provider.tool_name
                && provider.message == error.message
                && error.message == "tool start was rejected"),
            "native={native} name={name}: {family:?}"
        );
        assert_eq!(
            family
                .iter()
                .filter(|(_, e)| !matches!(e, Event::ToolRequest(_)))
                .count(),
            2
        );
    }
}

/// Rejected restore admission has no executor. Exercise both real dispatch
/// targets through interception and force the terminal itself to back up.
#[test]
fn refused_tool_start_retries_only_before_delivery() {
    use super::tool_terminal::recover_terminal_capacity;
    use crate::harness::tests::dispatch::{provider_tool_response, tool_error};

    for (name, action) in [
        ("slow", "recover"),
        ("slow", "cancel"),
        ("slow", "disconnect"),
        ("slow", "full"),
        ("wait", "timeout"),
    ] {
        let tmp = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(tmp.path()).expect("harness");
        let cid = ensure_test_user_agent(&mut h);
        let owner = connect_ready_configured_extension(
            &mut h,
            "owner",
            "configured-owner",
            tau_proto::ClientKind::Tool,
        );
        register_tool(&mut h, "owner", "slow");
        let sink = intercept_start(&mut h);
        let call = "blocked-start";
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("call tool".to_owned()))
            .expect("dispatch");
        let prompt = read_nth_prompt_created(&h, 0);
        h.handle_provider_response_finished(provider_tool_response(
            &prompt,
            call,
            name,
            CborValue::Map(vec![]),
        ))
        .expect("model call");
        assert!(matches!(
            intercepted_payload(&sink).0,
            Event::ToolStarted(_)
        ));
        sink.lock().expect("interceptor sink").clear();
        reject_semantic_admissions(&h, 1000);
        reply_start(&mut h, InterceptAction::Pass(None));
        let end = h.retained_start_deadline().expect("waiting for capacity");
        let starts = || {
            owner
                .lock()
                .expect("owner sink")
                .iter()
                .filter(|f| {
                    f.frame
                        .as_delivery()
                        .is_some_and(|d| d.executable_tool_start().is_some())
                })
                .count()
        };
        assert_eq!(starts(), 0);
        match action {
            "recover" | "cancel" => {
                let target = if action == "cancel" {
                    call
                } else {
                    "unrelated"
                };
                h.publish_event(
                    None,
                    Event::ToolCancelRequest(tau_proto::ToolCancelRequest {
                        target_call_id: target.into(),
                    }),
                );
                assert!(matches!(
                    intercepted_payload(&sink).0,
                    Event::ToolCancelRequest(_)
                ));
                recover_terminal_capacity(&mut h);
                assert_eq!(starts(), 0, "must not overtake a parked cancellation");
                reply_start(&mut h, InterceptAction::Pass(None));
                if action == "recover" {
                    assert_eq!(starts(), 1, "idle drain must consume the earlier wake");
                    h.handle_publication_capacity_ready();
                    assert_eq!(starts(), 1);
                    assert!(h.retained_start_deadline().is_none());
                    continue;
                }
            }
            "disconnect" => {
                h.handle_disconnect(&crate::test_connection_id("owner"));
                h.handle_publication_capacity_ready();
            }
            "full" => h.handle_publication_capacity_ready(),
            "timeout" => h.process_runtime_deadlines_at(end),
            _ => unreachable!(),
        }
        if action != "cancel" {
            assert!(matches!(
                intercepted_payload(&sink).0,
                Event::ProviderToolError(_)
            ));
            reply_start(&mut h, InterceptAction::Pass(None));
            assert!(
                h.tool_routing
                    .tool_runtime
                    .retained_terminals
                    .contains_key(call)
            );
        }
        recover_terminal_capacity(&mut h);
        assert!(h.retained_start_deadline().is_none());
        assert!(!h.tool_routing.tool_runtime.pending_tools.contains_key(call));
        assert_eq!(
            h.agent_runtime.agent_registry.agents[&cid]
                .execution
                .tools_in_flight,
            0
        );
        if action != "disconnect" {
            h.handle_extension_event(
                "owner",
                TestProtocolItem::Event(Event::ToolErrorReported(tool_error(call, name, "late"))),
            )
            .expect("late report");
        }
        let family = committed_request_family(&h, call);
        assert_eq!(starts(), 0);
        assert!(
            family
                .iter()
                .all(|(_, e)| !matches!(e, Event::ToolStarted(_)))
        );
        assert_eq!(
            family
                .iter()
                .filter(|(_, e)| matches!(e, Event::ProviderToolError(_) | Event::ToolCancelled(_)))
                .count(),
            1,
            "{family:?}"
        );
    }
}

/// A slow observer must not become the executor when the original owner
/// disconnects, even if the observer claims the same name before draining.
#[test]
fn queued_tool_start_keeps_its_original_executor() {
    use std::sync::mpsc;

    use crate::event::{ChannelSink, WriterCommand};
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let agent = durable_agent_id_for_conversation(&h, &cid);
    let log = h.runtime_io.event_log.clone();
    let (tx, rx) = mpsc::channel();
    let [owner, observer] = ["owner", "observer"].map(|name| {
        let id = crate::test_connection_id(name);
        let sink = ChannelSink::new(&tx, log.clone(), h.runtime_io.tx.clone(), id.clone())
            .expect("channel");
        h.runtime_io.bus.connect(tau_core::Connection::new(
            tau_core::PendingConnectionMetadata {
                id: Some(id.clone()),
                name: crate::test_extension_name(name),
                kind: tau_proto::ClientKind::Tool,
                origin: tau_core::ConnectionOrigin::InMemory,
            },
            Box::new(sink),
        ));
        mark_connected_test_extension_configured(&mut h, name, name, tau_proto::ClientKind::Tool);
        h.runtime_io
            .bus
            .set_subscriptions(
                &id,
                vec![],
                vec![EventSelector::Exact(tau_proto::EventName::TOOL_STARTED)],
            )
            .expect("subscribe");
        let WriterCommand::Follow { consumer, .. } = rx.recv().expect("writer");
        (id, consumer)
    });
    register_tool(&mut h, "owner", "queued");
    h.handle_extension_event(
        "observer",
        TestProtocolItem::Event(request("queued-call", "queued", agent)),
    )
    .expect("call");
    assert_eq!(log.max_consumer_lag().expect("pending").1, 1);
    let first = log.next_egress(owner.1).expect("owner delivery");
    let routed = first.frame_for(&owner.0);
    let start = routed
        .frame
        .as_delivery()
        .expect("delivery")
        .executable_tool_start()
        .expect("executor");
    assert_eq!(start.call_id.as_str(), "queued-call");
    log.acknowledge_egress(owner.1, &first);
    h.handle_disconnect(&owner.0);
    register_tool(&mut h, "observer", "queued");
    assert_eq!(
        h.tool_routing.registry.providers_for("queued")[0].connection_id,
        observer.0
    );
    let second = log.next_egress(observer.1).expect("observer delivery");
    let observed = second.frame_for(&observer.0);
    let delivery = observed.frame.as_delivery().expect("delivery");
    assert!(delivery.tool_start_observer);
    assert_eq!(delivery.event(), &Event::ToolStarted(start.clone()));
    log.acknowledge_egress(observer.1, &second);
}

/// The selected registry name determines both the recipient and its handler.
#[test]
fn ordinary_start_replacement_keeps_route_and_accepts_argument_edits() {
    for other in ["owner", "other"] {
        let tmp = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(tmp.path()).expect("harness");
        let cid = ensure_test_user_agent(&mut h);
        let id = durable_agent_id_for_conversation(&h, &cid);
        for owner in ["owner", "other"] {
            connect_ready_configured_extension(&mut h, owner, owner, tau_proto::ClientKind::Tool);
        }
        register_tool(&mut h, "owner", "work_replace");
        register_tool(&mut h, other, "work_edit");
        let sink = intercept_start(&mut h);
        h.handle_extension_event(
            "other",
            TestProtocolItem::Event(request("replace-start", "work_replace", id)),
        )
        .expect("peer call");
        let Event::ToolStarted(mut expected) = intercepted_payload(&sink).0 else {
            panic!("expected start")
        };
        expected.arguments = CborValue::Map(vec![(
            CborValue::Text("new".into()),
            CborValue::Text("edited".into()),
        )]);
        let mut replacement = expected.clone();
        replacement.tool_name = ToolName::new("work_edit");
        if other == "owner" {
            replacement.agent_id = tau_proto::AgentId::parse("redirected").expect("agent id");
            replacement.call_id = "redirected".into();
            replacement.originator = tau_proto::PromptOriginator::User;
        }
        reply_start(
            &mut h,
            InterceptAction::Pass(Some(Box::new(Event::ToolStarted(replacement)))),
        );
        assert!(
            matches!(committed_request_family(&h, "replace-start").as_slice(),
                [(_, Event::ToolRequest(_)), (_, Event::ToolStarted(start))]
                if start == &expected)
        );
        let result = final_tool_result("replace-start", "work_replace", "done");
        h.handle_extension_event(
            "owner",
            TestProtocolItem::Event(Event::ToolResultReported(result)),
        )
        .expect("owner result");
        assert!(
            h.tool_routing
                .tool_runtime
                .tombstones
                .completed_calls
                .contains("replace-start")
        );
    }
}

/// A peer request must commit before routing, install terminal ownership before
/// started delivery, retain rewritten metadata, accept routed ownerless
/// progress, and derive only harness-authored facts.
#[test]
fn committed_request_routes_after_publication_with_harness_derived_source() {
    let tmp = TempDir::new().expect("tempdir");
    let mut harness = quiet_provider_harness(tmp.path()).expect("harness");
    let debug_path = harness
        .enable_debug_log(&tmp.path().join("success-debug"))
        .expect("enable debug log");
    connect_ready_configured_extension(
        &mut harness,
        "requester-connection",
        "configured-requester",
        tau_proto::ClientKind::Provider,
    );
    connect_ready_configured_extension(
        &mut harness,
        "tool-connection",
        "configured-tool",
        tau_proto::ClientKind::Tool,
    );
    register_tool(&mut harness, "tool-connection", "request_test");
    connect_test_tool(&mut harness, "started-interceptor");
    harness
        .handle_extension_event(
            "started-interceptor",
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(tau_proto::EventName::TOOL_STARTED)],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("intercept started");
    let cid = ensure_test_user_agent(&mut harness);
    let agent_id = durable_agent_id_for_conversation(&harness, &cid);

    harness
        .handle_extension_event(
            "requester-connection",
            TestProtocolItem::Message(TestMessage::Emit(tau_proto::Emit {
                event: Box::new(request("peer-success", "request_test", agent_id.clone())),
                persist: false,
            })),
        )
        .expect("route committed request");

    assert_eq!(
        harness
            .tool_routing
            .tool_runtime
            .pending_tool_providers
            .get("peer-success")
            .map(tau_proto::ConnectionId::as_str),
        Some("tool-connection")
    );
    assert!(matches!(
        committed_request_family(&harness, "peer-success").as_slice(),
        [(Some(source), Event::ToolRequest(_))] if source == "requester-connection"
    ));
    harness
        .handle_extension_event(
            "started-interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(None),
            })),
        )
        .expect("commit started");
    assert!(matches!(
        committed_request_family(&harness, "peer-success").as_slice(),
        [
            (Some(request_source), Event::ToolRequest(committed)),
            (Some(started_source), Event::ToolStarted(started)),
        ] if request_source == "requester-connection"
            && started_source == HARNESS_CONNECTION_ID
            && started.agent_id == agent_id
            && started.arguments == committed.arguments
            && started.originator == extension_originator()
    ));
    harness
        .handle_extension_event(
            "tool-connection",
            TestProtocolItem::Event(Event::ToolProgressReported(tau_proto::ToolProgress {
                call_id: "peer-success".into(),
                tool_name: tau_proto::ToolName::new("forged"),
                message: Some("running".to_owned()),
                progress: None,
                display: None,
            })),
        )
        .expect("accept routed progress");
    assert!(event_log_events(&harness).iter().any(|event| matches!(
        event,
        Event::ToolProgress(progress)
            if progress.call_id.as_str() == "peer-success"
                && progress.message.as_deref() == Some("running")
    )));
    let debug = std::fs::read_to_string(debug_path).expect("read debug log");
    let names = debug
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("debug JSON"))
        .filter_map(|line| {
            matches!(
                line["event_name"].as_str(),
                Some("tool.request" | "tool.started")
            )
            .then(|| line["event_name"].as_str().expect("event name").to_owned())
        })
        .collect::<Vec<_>>();
    assert_eq!(names, ["tool.request", "tool.started"]);
}

/// Supplied persistence metadata controls restore persistence, and a durable
/// peer request records stable configured publisher identity rather than its
/// live connection.
#[test]
fn request_preserves_persistence_and_stable_restore_publisher() {
    let tmp = TempDir::new().expect("tempdir");
    let mut harness = quiet_provider_harness(tmp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "run-local-requester",
        "stable-requester",
        tau_proto::ClientKind::Core,
    );
    let cid = ensure_test_user_agent(&mut harness);
    let agent_id = durable_agent_id_for_conversation(&harness, &cid);

    for (call_id, persist) in [("durable-request", true), ("transient-request", false)] {
        harness
            .handle_extension_event(
                "run-local-requester",
                TestProtocolItem::Message(TestMessage::Emit(tau_proto::Emit {
                    event: Box::new(request(call_id, "missing", agent_id.clone())),
                    persist,
                })),
            )
            .expect("commit request");
    }

    let restore = harness
        .session_runtime
        .store
        .session_restore_events(harness.session_runtime.current_session_id.as_str())
        .expect("load restore events");
    let peer_requests = restore
        .iter()
        .filter(|record| {
            matches!(
                &record.event,
                Event::ToolRequest(request)
                    if matches!(
                        request.call_id.as_str(),
                        "durable-request" | "transient-request"
                    )
            )
        })
        .collect::<Vec<_>>();
    assert!(matches!(
        peer_requests.as_slice(),
        [record] if record.source == Some(tau_core::PersistedEventSource::Extension(
            crate::test_extension_name("stable-requester")
        ))
            && matches!(
                &record.event,
                Event::ToolRequest(request) if request.call_id.as_str() == "durable-request"
            )
    ));
}

/// A parked request from an obsolete configured generation may commit but must
/// not create bookkeeping, notices, routes, or derived events.
#[test]
fn stale_parked_request_commits_without_routing() {
    let tmp = TempDir::new().expect("tempdir");
    let mut harness = quiet_provider_harness(tmp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "requester",
        "configured-requester",
        tau_proto::ClientKind::Tool,
    );
    connect_test_tool(&mut harness, "interceptor");
    harness
        .handle_extension_event(
            "interceptor",
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(tau_proto::EventName::TOOL_REQUEST)],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("register interceptor");
    let cid = ensure_test_user_agent(&mut harness);
    let agent_id = durable_agent_id_for_conversation(&harness, &cid);

    harness
        .handle_extension_event(
            "requester",
            TestProtocolItem::Message(TestMessage::Emit(tau_proto::Emit {
                event: Box::new(request("stale-request", "missing", agent_id)),
                persist: false,
            })),
        )
        .expect("park request");
    harness
        .extensions
        .entries
        .get_mut("requester")
        .expect("requester")
        .instance_id = tau_proto::ExtensionInstanceId::new(99);
    harness
        .handle_extension_event(
            "interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(None),
            })),
        )
        .expect("commit stale request");

    assert!(matches!(
        committed_request_family(&harness, "stale-request").as_slice(),
        [(Some(source), Event::ToolRequest(_))] if source == "requester"
    ));
    assert!(
        !harness
            .tool_routing
            .tool_runtime
            .pending_tools
            .contains_key("stale-request")
    );
    assert!(
        !harness
            .tool_routing
            .tool_runtime
            .tombstones
            .completed_calls
            .contains("stale-request")
    );
}

/// An invalid same-name replacement falls back to the original request, while
/// preserving its publisher and persistence metadata through ordinary
/// interception.
#[test]
fn empty_call_id_replacement_falls_back_to_original_request() {
    let tmp = TempDir::new().expect("tempdir");
    let mut harness = quiet_provider_harness(tmp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "requester",
        "configured-requester",
        tau_proto::ClientKind::Core,
    );
    connect_test_tool(&mut harness, "interceptor");
    harness
        .handle_extension_event(
            "interceptor",
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(tau_proto::EventName::TOOL_REQUEST)],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("register interceptor");
    let cid = ensure_test_user_agent(&mut harness);
    let agent_id = durable_agent_id_for_conversation(&harness, &cid);

    harness
        .handle_extension_event(
            "requester",
            TestProtocolItem::Message(TestMessage::Emit(tau_proto::Emit {
                event: Box::new(request("original-request", "missing", agent_id.clone())),
                persist: false,
            })),
        )
        .expect("park original");
    harness
        .handle_extension_event(
            "interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(Some(Box::new(request("", "replacement", agent_id)))),
            })),
        )
        .expect("reject invalid replacement");

    assert!(matches!(
        committed_request_family(&harness, "original-request").first(),
        Some((Some(source), Event::ToolRequest(request)))
            if source == "requester" && request.tool_name.as_str() == "missing"
    ));
}

/// Unavailable routing must preserve extension-originated metadata, publish the
/// rejection before the canonical provider terminal and derived projection, and
/// retain a tombstone.
#[test]
fn unavailable_request_closes_with_ordered_harness_outcomes() {
    let tmp = TempDir::new().expect("tempdir");
    let mut harness = quiet_provider_harness(tmp.path()).expect("harness");
    let debug_path = harness
        .enable_debug_log(&tmp.path().join("debug"))
        .expect("enable debug log");
    connect_ready_configured_extension(
        &mut harness,
        "requester",
        "configured-requester",
        tau_proto::ClientKind::Provider,
    );
    let cid = ensure_test_user_agent(&mut harness);
    let agent_id = durable_agent_id_for_conversation(&harness, &cid);

    harness
        .handle_extension_event(
            "requester",
            TestProtocolItem::Message(TestMessage::Emit(tau_proto::Emit {
                event: Box::new(request("unavailable-request", "absent", agent_id)),
                persist: false,
            })),
        )
        .expect("close unavailable request");

    assert!(matches!(
        committed_request_family(&harness, "unavailable-request").as_slice(),
        [
            (Some(request_source), Event::ToolRequest(_)),
            (Some(rejected_source), Event::ToolRejected(rejected)),
            (Some(provider_error_source), Event::ProviderToolError(provider_error)),
            (Some(error_source), Event::ToolError(error)),
        ] if request_source == "requester"
            && rejected_source == HARNESS_CONNECTION_ID
            && error_source == HARNESS_CONNECTION_ID
            && provider_error_source == HARNESS_CONNECTION_ID
            && rejected.originator == extension_originator()
            && error.originator == extension_originator()
            && provider_error.originator == extension_originator()
    ));
    assert!(
        !harness
            .tool_routing
            .tool_runtime
            .pending_tools
            .contains_key("unavailable-request")
    );
    assert!(
        harness
            .tool_routing
            .tool_runtime
            .tombstones
            .completed_calls
            .contains("unavailable-request")
    );
    let debug = std::fs::read_to_string(debug_path).expect("read debug log");
    let names = debug
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("debug JSON"))
        .filter_map(|line| {
            let name = line["event_name"].as_str()?.to_owned();
            matches!(
                name.as_str(),
                "tool.request" | "tool.rejected" | "tool.error" | "provider.tool_error"
            )
            .then_some(name)
        })
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        [
            "tool.request",
            "tool.rejected",
            "provider.tool_error",
            "tool.error"
        ]
    );
}

/// Request authority is exact and default-deny, and structurally empty
/// correlation is rejected before generic publication.
#[test]
fn request_authority_and_empty_call_id_fail_before_commit() {
    let tmp = TempDir::new().expect("tempdir");
    let mut harness = quiet_provider_harness(tmp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "wrong-kind",
        "configured-action",
        tau_proto::ClientKind::Action,
    );
    connect_ready_configured_extension(
        &mut harness,
        "requester",
        "configured-requester",
        tau_proto::ClientKind::Tool,
    );
    let cid = ensure_test_user_agent(&mut harness);
    let agent_id = durable_agent_id_for_conversation(&harness, &cid);

    for (source, call_id) in [("wrong-kind", "wrong-kind-call"), ("requester", "")] {
        harness
            .handle_extension_event(
                source,
                TestProtocolItem::Message(TestMessage::Emit(tau_proto::Emit {
                    event: Box::new(request(call_id, "missing", agent_id.clone())),
                    persist: false,
                })),
            )
            .expect("reject request");
    }

    assert!(committed_request_family(&harness, "wrong-kind-call").is_empty());
    assert!(
        !harness
            .tool_routing
            .tool_runtime
            .pending_tools
            .contains_key("")
    );
}

/// A non-transient request whose target cannot enter the session restore stream
/// fails generic commit and therefore cannot run downstream routing.
#[test]
fn unloaded_agent_restore_failure_aborts_request_commit() {
    let tmp = TempDir::new().expect("tempdir");
    let mut harness = quiet_provider_harness(tmp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "requester",
        "configured-requester",
        tau_proto::ClientKind::Core,
    );
    let routed = connect_test_client(&mut harness, "observer", tau_proto::ClientKind::Ui);
    harness
        .complete_subscription(
            &crate::test_connection_id("observer"),
            Vec::new(),
            vec![EventSelector::Exact(tau_proto::EventName::TOOL_REQUEST)],
        )
        .expect("subscribe live observer");

    harness
        .handle_extension_event(
            "requester",
            TestProtocolItem::Message(TestMessage::Emit(tau_proto::Emit {
                event: Box::new(request(
                    "unloaded-request",
                    "missing",
                    tau_proto::AgentId::parse("not-loaded").expect("agent id"),
                )),
                persist: true,
            })),
        )
        .expect("store failure is surfaced as a harness fact");

    assert!(
        !harness
            .session_runtime
            .store
            .session_restore_events(harness.session_runtime.current_session_id.as_str())
            .expect("load restore events")
            .iter()
            .any(|record| {
                matches!(
                    &record.event,
                    Event::ToolRequest(request)
                        if request.call_id.as_str() == "unloaded-request"
                )
            })
    );
    assert!(
        !committed_request_family(&harness, "unloaded-request")
            .iter()
            .any(|(_, event)| !matches!(event, Event::ToolRequest(_)))
    );
    assert!(
        !harness
            .tool_routing
            .tool_runtime
            .pending_tools
            .contains_key("unloaded-request")
    );
    assert!(
        !harness
            .tool_routing
            .tool_runtime
            .tombstones
            .completed_calls
            .contains("unloaded-request")
    );
    assert!(!routed.lock().expect("routed events").iter().any(|routed| {
        matches!(
            &routed.frame,
            HarnessOutputMessage::Deliver(delivery)
                if matches!(
                    delivery.event.as_ref(),
                    Event::ToolRequest(request)
                        if request.call_id.as_str() == "unloaded-request"
                )
        )
    }));
}

/// Pre-Ready requests remain ordinary retained operational messages, including
/// the exact encoded `persist=false` envelope charged to activation accounting.
#[test]
fn pre_ready_request_preserves_retained_accounting() {
    let tmp = TempDir::new().expect("tempdir");
    let mut harness = quiet_provider_harness(tmp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "requester",
        "configured-requester",
        tau_proto::ClientKind::Provider,
    );
    harness
        .extensions
        .entries
        .get_mut("requester")
        .expect("requester")
        .state = path_crate_extension::ExtensionState::Handshaking;
    let cid = ensure_test_user_agent(&mut harness);
    let agent_id = durable_agent_id_for_conversation(&harness, &cid);
    let event = request("retained-request", "missing", agent_id);
    let expected_bytes = Harness::encoded_emit_size(&event, false);

    harness
        .handle_extension_event(
            "requester",
            TestProtocolItem::Message(TestMessage::Emit(tau_proto::Emit {
                event: Box::new(event),
                persist: false,
            })),
        )
        .expect("retain request");
    let stage = &harness.extensions.activation_staging["requester"];
    assert_eq!(stage.retained_message_count, 1);
    assert_eq!(stage.retained_message_bytes, expected_bytes);
    assert!(committed_request_family(&harness, "retained-request").is_empty());

    harness
        .handle_extension_message(
            &crate::test_connection_id("requester"),
            TestMessage::Ready(Default::default()),
        )
        .expect("activate requester");
    assert!(matches!(
        committed_request_family(&harness, "retained-request").first(),
        Some((Some(source), Event::ToolRequest(_))) if source == "requester"
    ));
}

/// Harness-internal request publication has no authenticated peer context and
/// therefore must not enter the peer routing consumer a second time.
#[test]
fn internal_request_publication_does_not_route_as_peer_input() {
    let tmp = TempDir::new().expect("tempdir");
    let mut harness = quiet_provider_harness(tmp.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut harness);
    let agent_id = durable_agent_id_for_conversation(&harness, &cid);

    harness.publish_event(
        Some(&crate::test_connection_id(HARNESS_CONNECTION_ID)),
        request("internal-observation", "missing", agent_id),
    );

    assert!(matches!(
        committed_request_family(&harness, "internal-observation").as_slice(),
        [(Some(source), Event::ToolRequest(_))] if source == HARNESS_CONNECTION_ID
    ));
    assert!(
        !harness
            .tool_routing
            .tool_runtime
            .pending_tools
            .contains_key("internal-observation")
    );
    assert!(
        !harness
            .tool_routing
            .tool_runtime
            .tombstones
            .completed_calls
            .contains("internal-observation")
    );
}

/// Ownerless peer requests must accept terminal reports from only their exact
/// routed provider, publish canonical closure, and release all live mappings.
#[test]
fn routed_peer_requests_complete_from_terminal_reports() {
    for (kind, outcome) in [tau_proto::ClientKind::Tool, tau_proto::ClientKind::Provider]
        .into_iter()
        .flat_map(|kind| ["result", "error", "cancel"].map(|outcome| (kind.clone(), outcome)))
    {
        let tmp = TempDir::new().expect("tempdir");
        let mut harness = quiet_provider_harness(tmp.path()).expect("harness");
        connect_ready_configured_extension(
            &mut harness,
            "requester",
            "configured-requester",
            tau_proto::ClientKind::Provider,
        );
        connect_ready_configured_extension(
            &mut harness,
            "tool-owner",
            "configured-tool",
            kind.clone(),
        );
        connect_ready_configured_extension(
            &mut harness,
            "wrong-tool",
            "configured-wrong-tool",
            kind.clone(),
        );
        let cid = ensure_test_user_agent(&mut harness);
        let scope = if kind == tau_proto::ClientKind::Provider {
            let model = harness.config.selected_model.clone().expect("model");
            harness
                .provider_runtime
                .model_routes
                .insert(model.clone(), crate::test_connection_id("tool-owner"));
            Some(model.provider)
        } else {
            None
        };
        register_scoped_tool(&mut harness, "tool-owner", "peer_terminal", scope);
        let agent_id = durable_agent_id_for_conversation(&harness, &cid);
        let call_id = format!("peer-{outcome}");
        harness
            .handle_extension_event(
                "requester",
                TestProtocolItem::Message(TestMessage::Emit(tau_proto::Emit {
                    event: Box::new(request(&call_id, "peer_terminal", agent_id)),
                    persist: false,
                })),
            )
            .expect("route peer request");
        assert_eq!(
            harness
                .agent_stats_snapshot(&cid)
                .expect("stats after route")
                .turn_activity,
            tau_proto::AgentTurnActivity::Manipulating
        );

        let report = match outcome {
            "result" => Event::ToolResultReported(tau_proto::ToolResult {
                captured_output: None,
                presentation: Default::default(),
                call_id: call_id.as_str().into(),
                tool_name: tau_proto::ToolName::new("forged"),
                tool_type: tau_proto::ToolType::Function,
                result: CborValue::Text("ok".to_owned()),
                provider_content: Vec::new(),
                kind: tau_proto::ToolResultKind::Final,
                display: None,
                originator: extension_originator(),
            }),
            "error" => Event::ToolErrorReported(tau_proto::ToolError {
                captured_output: None,
                presentation: Default::default(),
                call_id: call_id.as_str().into(),
                tool_name: tau_proto::ToolName::new("forged"),
                tool_type: tau_proto::ToolType::Function,
                message: "failed".to_owned(),
                details: None,
                display: None,
                originator: extension_originator(),
            }),
            "cancel" => Event::ToolCancelledReported(tau_proto::ToolCancelled {
                output: None,
                captured_output: None,
                presentation: Default::default(),
                call_id: call_id.as_str().into(),
                tool_name: tau_proto::ToolName::new("forged"),
                tool_type: tau_proto::ToolType::Function,
                display: None,
            }),
            _ => unreachable!(),
        };
        harness
            .handle_extension_event("wrong-tool", TestProtocolItem::Event(report.clone()))
            .expect("commit wrong-owner report without closure");
        assert!(
            harness
                .tool_routing
                .tool_runtime
                .pending_tools
                .contains_key(call_id.as_str())
        );
        assert_eq!(
            harness
                .tool_routing
                .tool_runtime
                .pending_tool_providers
                .get(call_id.as_str())
                .map(tau_proto::ConnectionId::as_str),
            Some("tool-owner")
        );
        assert!(
            !committed_request_family(&harness, &call_id)
                .iter()
                .any(|(_, event)| matches!(
                    event,
                    Event::ToolResult(_)
                        | Event::ToolError(_)
                        | Event::ToolCancelled(_)
                        | Event::ProviderToolResult(_)
                        | Event::ProviderToolError(_)
                ))
        );
        harness
            .handle_extension_event("tool-owner", TestProtocolItem::Event(report))
            .expect("commit terminal report");

        let family = committed_request_family(&harness, &call_id);
        assert!(family.iter().any(|(source, event)| {
            source.as_deref() == Some(HARNESS_CONNECTION_ID)
                && match (outcome, event) {
                    ("result", Event::ToolResult(result)) => {
                        result.tool_name.as_str() == "peer_terminal"
                    }
                    ("error", Event::ToolError(error)) => {
                        error.tool_name.as_str() == "peer_terminal"
                    }
                    ("cancel", Event::ToolCancelled(cancelled)) => {
                        cancelled.tool_name.as_str() == "peer_terminal"
                    }
                    _ => false,
                }
        }));
        assert!(
            !harness
                .tool_routing
                .tool_runtime
                .pending_tools
                .contains_key(call_id.as_str())
        );
        assert!(
            !harness
                .tool_routing
                .tool_runtime
                .pending_tool_providers
                .contains_key(call_id.as_str())
        );
        assert!(
            harness
                .tool_routing
                .tool_runtime
                .tombstones
                .completed_calls
                .contains(call_id.as_str())
        );
        assert_eq!(
            harness
                .agent_stats_snapshot(&cid)
                .expect("stats after terminal")
                .turn_activity,
            tau_proto::AgentTurnActivity::Idle,
            "{outcome} must clear peer-call activity"
        );
    }
}

/// Disconnecting the exact routed owner terminalizes an ownerless peer request,
/// releases every live correlation map, and retains its completion tombstone.
#[test]
fn routed_peer_request_owner_disconnect_closes_and_cleans_up() {
    let tmp = TempDir::new().expect("tempdir");
    let mut harness = quiet_provider_harness(tmp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "requester",
        "configured-requester",
        tau_proto::ClientKind::Provider,
    );
    connect_ready_configured_extension(
        &mut harness,
        "tool-owner",
        "configured-tool",
        tau_proto::ClientKind::Tool,
    );
    register_tool(&mut harness, "tool-owner", "disconnect_tool");
    let cid = ensure_test_user_agent(&mut harness);
    let agent_id = durable_agent_id_for_conversation(&harness, &cid);
    harness
        .handle_extension_event(
            "requester",
            TestProtocolItem::Message(TestMessage::Emit(tau_proto::Emit {
                event: Box::new(request("disconnect-request", "disconnect_tool", agent_id)),
                persist: false,
            })),
        )
        .expect("route request");

    harness.handle_disconnect(&crate::test_connection_id("tool-owner"));

    assert!(
        committed_request_family(&harness, "disconnect-request")
            .iter()
            .any(|(source, event)| matches!(
                (source.as_deref(), event),
                (Some(HARNESS_CONNECTION_ID), Event::ToolError(_))
            ))
    );
    assert!(
        !harness
            .tool_routing
            .tool_runtime
            .pending_tools
            .contains_key("disconnect-request")
    );
    assert!(
        !harness
            .tool_routing
            .tool_runtime
            .pending_tool_providers
            .contains_key("disconnect-request")
    );
    assert!(
        !harness
            .tool_routing
            .tool_runtime
            .peer_tool_requests
            .contains("disconnect-request")
    );
    assert!(
        harness
            .tool_routing
            .tool_runtime
            .tombstones
            .completed_calls
            .contains("disconnect-request")
    );
}

/// Tool/Core ambient declarations must pass ordinary admission, replace one
/// source contribution, union sources, and update stats without persistence.
#[test]
fn ambient_indicator_declarations_replace_and_union_through_protocol_intake() {
    let tmp = TempDir::new().expect("tempdir");
    let mut harness = quiet_provider_harness(tmp.path()).expect("harness");
    for (connection, name) in [("timer-a", "configured-a"), ("timer-b", "configured-b")] {
        connect_ready_configured_extension(
            &mut harness,
            connection,
            name,
            tau_proto::ClientKind::Tool,
        );
    }
    let cid = ensure_test_user_agent(&mut harness);
    let agent_id = durable_agent_id_for_conversation(&harness, &cid);
    let emit = |indicators| {
        TestProtocolItem::Message(TestMessage::Emit(tau_proto::Emit {
            event: Box::new(Event::AgentRuntimeIndicatorsDeclared(
                tau_proto::AgentRuntimeIndicatorsDeclared {
                    agent_id: agent_id.clone(),
                    indicators,
                },
            )),
            persist: true,
        }))
    };

    harness
        .handle_extension_event(
            "timer-a",
            emit(vec![tau_proto::AgentRuntimeIndicator::TimerScheduled]),
        )
        .expect("first source");
    harness
        .handle_extension_event(
            "timer-b",
            emit(vec![tau_proto::AgentRuntimeIndicator::TimerScheduled]),
        )
        .expect("second source");
    assert_eq!(
        harness
            .agent_stats_snapshot(&cid)
            .expect("union stats")
            .turn_activity,
        tau_proto::AgentTurnActivity::TimerScheduled
    );
    let roster = harness
        .build_session_agent_list(
            &harness.session_runtime.current_session_id.clone(),
            tau_proto::SessionAgentListScope::Current,
        )
        .expect("live roster");
    assert_eq!(
        roster
            .iter()
            .find(|entry| entry.agent_id == agent_id)
            .and_then(|entry| entry.turn_activity),
        Some(tau_proto::AgentTurnActivity::TimerScheduled)
    );

    harness
        .handle_extension_event("timer-a", emit(Vec::new()))
        .expect("replace first source");
    assert_eq!(
        harness
            .agent_stats_snapshot(&cid)
            .expect("remaining source stats")
            .turn_activity,
        tau_proto::AgentTurnActivity::TimerScheduled
    );
    harness
        .handle_extension_event("timer-b", emit(Vec::new()))
        .expect("replace second source");
    assert_eq!(
        harness
            .agent_stats_snapshot(&cid)
            .expect("cleared stats")
            .turn_activity,
        tau_proto::AgentTurnActivity::Idle
    );

    harness
        .handle_extension_event(
            "timer-a",
            emit(vec![tau_proto::AgentRuntimeIndicator::TimerScheduled]),
        )
        .expect("restore source contribution");
    harness.handle_disconnect(&tau_proto::ConnectionId::parse("timer-a").expect("connection"));
    assert_eq!(
        harness
            .agent_stats_snapshot(&cid)
            .expect("disconnect cleanup stats")
            .turn_activity,
        tau_proto::AgentTurnActivity::Idle
    );
}

/// Duplicate complete-set entries violate the bounded declaration contract and
/// disconnect the configured source instead of changing ambient state.
#[test]
fn ambient_indicator_declaration_rejects_duplicates() {
    let tmp = TempDir::new().expect("tempdir");
    let mut harness = quiet_provider_harness(tmp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "timer-source",
        "configured-timer",
        tau_proto::ClientKind::Tool,
    );
    let cid = ensure_test_user_agent(&mut harness);
    let agent_id = durable_agent_id_for_conversation(&harness, &cid);
    harness
        .handle_extension_event(
            "timer-source",
            TestProtocolItem::Message(TestMessage::Emit(tau_proto::Emit {
                event: Box::new(Event::AgentRuntimeIndicatorsDeclared(
                    tau_proto::AgentRuntimeIndicatorsDeclared {
                        agent_id,
                        indicators: vec![
                            tau_proto::AgentRuntimeIndicator::TimerScheduled,
                            tau_proto::AgentRuntimeIndicator::TimerScheduled,
                        ],
                    },
                )),
                persist: false,
            })),
        )
        .expect("declaration intake");
    assert_eq!(
        harness
            .agent_stats_snapshot(&cid)
            .expect("unchanged stats")
            .turn_activity,
        tau_proto::AgentTurnActivity::Idle
    );
    assert!(
        harness
            .extensions
            .entries
            .get("timer-source")
            .is_none_or(|entry| { entry.state == crate::extension::ExtensionState::Disconnected })
    );
}

/// A configured caller's agent correlation does not confer model-side
/// shutdown authority, even when that agent's role has opted in.
#[test]
fn peer_request_cannot_invoke_agent_shutdown() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut h,
        "requester",
        "configured-requester",
        tau_proto::ClientKind::Core,
    );
    h.config
        .available_roles
        .get_mut(&h.config.selected_role)
        .expect("selected role")
        .enable_tools
        .push(tau_proto::ToolName::new("shutdown"));
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let Event::ToolRequest(mut request) = request("peer-shutdown", "shutdown", agent_id) else {
        unreachable!("fixture constructs tool requests");
    };
    request.arguments = CborValue::Map(Vec::new());
    h.handle_extension_event(
        "requester",
        TestProtocolItem::Message(TestMessage::Emit(tau_proto::Emit {
            event: Box::new(Event::ToolRequest(request)),
            persist: false,
        })),
    )
    .expect("settle unauthorized peer call");
    assert!(!h.ui_runtime.shutdown_requested);
    assert!(event_log_events(&h).iter().any(|event| matches!(
        event,
        Event::ProviderToolError(error)
            if error.call_id.as_str() == "peer-shutdown"
                && error.message == "Only an agent can invoke `shutdown`."
    )));
    h.shutdown().expect("cleanup");
}

/// Trusted peer-internal requests use loaded-agent runtime correlation for
/// start/wait state; terminal completion and agent unload must settle
/// accounting and clear that correlation without assigning transcript
/// ownership.
#[test]
fn peer_request_for_internal_tool_uses_loaded_agent_correlation() {
    let tmp = TempDir::new().expect("tempdir");
    let mut harness = quiet_provider_harness(tmp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "requester",
        "configured-requester",
        tau_proto::ClientKind::Core,
    );
    let cid = ensure_test_user_agent(&mut harness);
    let agent_id = durable_agent_id_for_conversation(&harness, &cid);

    harness
        .handle_extension_event(
            "requester",
            TestProtocolItem::Message(TestMessage::Emit(tau_proto::Emit {
                event: Box::new(request("peer-internal", "skill", agent_id.clone())),
                persist: false,
            })),
        )
        .expect("route internal request");

    let family = committed_request_family(&harness, "peer-internal");
    assert!(family.iter().any(|(source, event)| matches!(
        (source.as_deref(), event),
        (Some(HARNESS_CONNECTION_ID), Event::ToolStarted(started))
            if started.call_id.as_str() == "peer-internal"
    )));
    assert!(
        !family
            .iter()
            .any(|(_, event)| matches!(event, Event::ToolRejected(_)))
    );
    assert_eq!(
        harness
            .tool_routing
            .tool_runtime
            .peer_internal_tool_agents
            .get("peer-internal"),
        Some(&cid)
    );
    assert_eq!(
        harness.agent_runtime.agent_registry.agents[&cid]
            .execution
            .tools_in_flight,
        1
    );
    assert_eq!(
        harness.agent_runtime.agent_registry.agents[&cid]
            .execution
            .tools_total,
        1
    );
    assert!(harness.wait_tracks_call_for_test(&"peer-internal".into()));
    let transcript_nodes = default_agent_tree(&harness).nodes().len();

    harness.finish_prebuilt_internal_tool_result(tau_proto::ToolResult {
        captured_output: None,
        presentation: Default::default(),
        call_id: "peer-internal".into(),
        tool_name: tau_proto::ToolName::new("skill"),
        tool_type: tau_proto::ToolType::Function,
        result: CborValue::Text("loaded".to_owned()),
        provider_content: Vec::new(),
        kind: tau_proto::ToolResultKind::Final,
        display: None,
        originator: extension_originator(),
    });
    assert!(
        committed_request_family(&harness, "peer-internal")
            .iter()
            .any(|(_, event)| matches!(event, Event::ToolResult(_)))
    );
    assert!(
        !harness
            .tool_routing
            .tool_runtime
            .pending_tools
            .contains_key("peer-internal")
    );
    assert_eq!(
        harness.agent_runtime.agent_registry.agents[&cid]
            .execution
            .tools_in_flight,
        0
    );
    assert_eq!(default_agent_tree(&harness).nodes().len(), transcript_nodes);

    harness
        .handle_extension_event(
            "requester",
            TestProtocolItem::Message(TestMessage::Emit(tau_proto::Emit {
                event: Box::new(request("peer-internal-error", "skill", agent_id.clone())),
                persist: false,
            })),
        )
        .expect("route internal error fixture");
    harness.finish_harness_owned_tool_with_error(
        &cid,
        "peer-internal-error".into(),
        tau_proto::ToolName::new("skill"),
        tau_proto::ToolType::Function,
        "failed".to_owned(),
        None,
    );
    assert!(
        committed_request_family(&harness, "peer-internal-error")
            .iter()
            .any(|(_, event)| matches!(event, Event::ToolError(_)))
    );
    assert!(
        !harness
            .tool_routing
            .tool_runtime
            .pending_tools
            .contains_key("peer-internal-error")
    );
    assert_eq!(
        harness.agent_runtime.agent_registry.agents[&cid]
            .execution
            .tools_in_flight,
        0
    );
    assert_eq!(default_agent_tree(&harness).nodes().len(), transcript_nodes);

    let total_before_message = harness.agent_runtime.agent_registry.agents[&cid]
        .execution
        .tools_total;
    harness
        .handle_extension_event(
            "requester",
            TestProtocolItem::Message(TestMessage::Emit(tau_proto::Emit {
                event: Box::new(request(
                    "peer-internal-message",
                    "message",
                    agent_id.clone(),
                )),
                persist: false,
            })),
        )
        .expect("dispatch invalid message request");
    assert!(
        committed_request_family(&harness, "peer-internal-message")
            .iter()
            .any(|(_, event)| matches!(event, Event::ToolError(_)))
    );
    assert_eq!(
        harness.agent_runtime.agent_registry.agents[&cid]
            .execution
            .tools_total,
        total_before_message + 1
    );
    assert_eq!(
        harness.agent_runtime.agent_registry.agents[&cid]
            .execution
            .tools_in_flight,
        0
    );
    assert!(
        !harness
            .tool_routing
            .tool_runtime
            .peer_internal_tool_agents
            .contains_key("peer-internal-message")
    );

    harness
        .handle_extension_event(
            "requester",
            TestProtocolItem::Message(TestMessage::Emit(tau_proto::Emit {
                event: Box::new(request("peer-internal-unload", "skill", agent_id)),
                persist: false,
            })),
        )
        .expect("route pending internal request");
    harness.remove_agent(&cid);
    assert!(
        committed_request_family(&harness, "peer-internal-unload")
            .iter()
            .any(|(_, event)| matches!(event, Event::ToolError(_)))
    );
    assert!(
        !harness
            .tool_routing
            .tool_runtime
            .pending_tools
            .contains_key("peer-internal-unload")
    );
    assert!(
        !harness
            .tool_routing
            .tool_runtime
            .peer_internal_tool_agents
            .contains_key("peer-internal-unload")
    );
    assert!(
        harness
            .tool_routing
            .tool_runtime
            .tombstones
            .completed_calls
            .contains("peer-internal-unload")
    );
}

/// Peer-internal request/start/terminal projections for an ephemeral agent must
/// remain absent from durable debug JSONL despite ownerless terminal
/// publication.
#[test]
fn peer_internal_ephemeral_lifecycle_is_suppressed_from_debug_log() {
    let tmp = TempDir::new().expect("tempdir");
    let mut harness = quiet_provider_harness(tmp.path()).expect("harness");
    harness.install_internal_tool_handlers(vec![std::sync::Arc::new(PeerBackgroundTool)]);
    let debug_path = harness
        .enable_debug_log(&tmp.path().join("ephemeral-debug"))
        .expect("enable debug log");
    connect_ready_configured_extension(
        &mut harness,
        "requester",
        "configured-requester",
        tau_proto::ClientKind::Core,
    );
    harness
        .handle_ui_create_agent_from(
            &crate::test_connection_id("ui-create-test"),
            tau_proto::UiCreateAgent {
                response_schema: None,
                request_id: "test-create-request".to_owned(),
                literal: false,
                session_id: "s1"
                    .parse::<tau_proto::SessionId>()
                    .expect("known-safe SessionId must be valid"),
                role: "engineer".to_owned(),
                model_override: None,
                effort_override: None,
                metadata: Vec::new(),
                initial_prompt: None,
                message_class: tau_proto::PromptMessageClass::User,
                originator: tau_proto::PromptOriginator::User,
                ctx_id: None,
                parent_agent: None,
                ephemeral: true,
            },
        )
        .expect("create ephemeral agent");
    let agent_id = event_log_events(&harness)
        .into_iter()
        .find_map(|event| match event {
            Event::AgentStarted(started) if started.ephemeral => Some(started.agent_id),
            _ => None,
        })
        .expect("ephemeral agent id");

    harness
        .handle_extension_event(
            "requester",
            TestProtocolItem::Message(TestMessage::Emit(tau_proto::Emit {
                event: Box::new(request(
                    "ephemeral-peer-internal",
                    "peer_background",
                    agent_id,
                )),
                persist: false,
            })),
        )
        .expect("route ephemeral internal request");
    harness.finish_prebuilt_internal_tool_result(tau_proto::ToolResult {
        captured_output: None,
        presentation: Default::default(),
        call_id: "ephemeral-peer-internal".into(),
        tool_name: tau_proto::ToolName::new("peer_background"),
        tool_type: tau_proto::ToolType::Function,
        result: CborValue::Text("done".to_owned()),
        provider_content: Vec::new(),
        kind: tau_proto::ToolResultKind::Final,
        display: None,
        originator: extension_originator(),
    });

    let debug = std::fs::read_to_string(debug_path).expect("read debug log");
    assert!(!debug.contains("ephemeral-peer-internal"));
}

#[test]
fn parked_peer_terminals_survive_preview_teardown_once() {
    let tmp = TempDir::new().expect("tempdir");
    let mut harness = quiet_provider_harness(tmp.path()).expect("harness");
    let debug_path = harness
        .enable_debug_log(&tmp.path().join("preview-debug"))
        .expect("enable debug log");
    connect_ready_configured_extension(
        &mut harness,
        "requester",
        "configured-requester",
        tau_proto::ClientKind::Core,
    );
    let agent_id = harness
        .try_create_preview_agent(&harness.config.selected_role.clone())
        .expect("preview");
    // A preview can retire while a protected terminal is still intercepted.
    // Keep both an already-failed peer call and a pending skill whose only
    // terminal will be the unload failure.
    let pending = "ephemeral-peer-internal-pending";
    let failed = "ephemeral-peer-internal-failed";
    let cid = harness.agent_runtime.agent_registry.agent_routes[&agent_id].clone();
    intercept_start(&mut harness);
    for (call, action) in [
        (pending, InterceptAction::Pass(None)),
        (failed, InterceptAction::Drop),
    ] {
        harness
            .handle_extension_event(
                "requester",
                TestProtocolItem::Event(request(call, "skill", agent_id.clone())),
            )
            .expect("peer request");
        reply_start(&mut harness, action);
    }
    assert!(harness.runtime_io.publication.pending_intercept.is_some());
    harness.remove_agent_expected(&cid);
    for (call, outstanding) in [(failed, 2), (pending, 1)] {
        assert_eq!(
            harness.agent_runtime.agent_registry.agents[&cid]
                .execution
                .tools_in_flight,
            outstanding
        );
        let rt = &harness.tool_routing.tool_runtime;
        assert_eq!(rt.peer_internal_tool_agents.get(call), Some(&cid));
        assert!(!rt.tombstones.completed_calls.contains(call));
        assert!(harness.tool_call_targets_ephemeral_agent(&call.into()));
        reply_start(&mut harness, InterceptAction::Pass(None));
        let rt = &harness.tool_routing.tool_runtime;
        assert!(!rt.pending_tools.contains_key(call));
        assert!(rt.tombstones.completed_calls.contains(call));
        assert!(harness.tool_call_targets_ephemeral_agent(&call.into()));
    }
    assert!(harness.runtime_io.publication.pending_intercept.is_none());
    assert!(
        !harness
            .agent_runtime
            .agent_registry
            .agents
            .contains_key(&cid)
    );
    for call in [failed, pending] {
        harness.finish_prebuilt_internal_tool_result(final_tool_result(call, "skill", "late"));
        let mut events = committed_request_family(&harness, call);
        events.retain(|(_, event)| !matches!(event, Event::ToolRequest(_) | Event::ToolStarted(_)));
        let [
            (_, Event::ProviderToolError(error)),
            (_, Event::ToolError(display)),
        ] = events.as_slice()
        else {
            panic!("expected one canonical error and one projection: {events:?}");
        };
        assert_eq!(error.message, display.message);
        assert_eq!(error.message.contains("agent unloaded"), call == pending);
    }
    let debug = std::fs::read_to_string(debug_path).expect("read debug log");
    assert!(!debug.contains("ephemeral-peer-internal"));
}

/// A real internal handler may background a trusted peer request; placeholder
/// and terminal facts remain ownerless while accounting and correlation settle.
#[test]
fn peer_internal_background_handler_completes_without_transcript_fold() {
    let tmp = TempDir::new().expect("tempdir");
    let mut harness = quiet_provider_harness(tmp.path()).expect("harness");
    harness.install_internal_tool_handlers(vec![std::sync::Arc::new(PeerBackgroundTool)]);
    let sink = connect_ready_configured_extension(
        &mut harness,
        "requester",
        "configured-requester",
        tau_proto::ClientKind::Core,
    );
    harness
        .runtime_io
        .bus
        .set_subscriptions(
            &crate::test_connection_id("requester"),
            vec![],
            vec![EventSelector::Exact(tau_proto::EventName::TOOL_STARTED)],
        )
        .expect("subscribe");
    let cid = ensure_test_user_agent(&mut harness);
    let agent_id = durable_agent_id_for_conversation(&harness, &cid);
    let transcript_nodes = default_agent_tree(&harness).nodes().len();

    harness
        .handle_extension_event(
            "requester",
            TestProtocolItem::Message(TestMessage::Emit(tau_proto::Emit {
                event: Box::new(request(
                    "peer-internal-background",
                    "peer_background",
                    agent_id.clone(),
                )),
                persist: false,
            })),
        )
        .expect("background peer-internal request");
    assert!(sink.lock().expect("sink").iter().filter_map(|frame| frame.frame.as_delivery()).any(|delivery| {
        delivery.tool_start_observer && matches!(delivery.event(), Event::ToolStarted(start) if start.call_id.as_str() == "peer-internal-background")
    }));
    assert!(
        harness
            .tool_routing
            .tool_runtime
            .tool_turn
            .is_backgrounded(&"peer-internal-background".into())
    );
    assert!(
        committed_request_family(&harness, "peer-internal-background")
            .iter()
            .any(|(_, event)| matches!(
                event,
                Event::ProviderToolResult(result)
                    if result.kind == tau_proto::ToolResultKind::BackgroundPlaceholder
            ))
    );
    assert_eq!(
        harness.agent_runtime.agent_registry.agents[&cid]
            .execution
            .tools_total,
        1
    );
    assert_eq!(
        harness.agent_runtime.agent_registry.agents[&cid]
            .execution
            .tools_in_flight,
        1
    );

    harness.finish_prebuilt_internal_tool_result(tau_proto::ToolResult {
        captured_output: None,
        presentation: Default::default(),
        call_id: "peer-internal-background".into(),
        tool_name: tau_proto::ToolName::new("peer_background"),
        tool_type: tau_proto::ToolType::Function,
        result: CborValue::Text("done".to_owned()),
        provider_content: Vec::new(),
        kind: tau_proto::ToolResultKind::Final,
        display: None,
        originator: extension_originator(),
    });
    assert!(event_log_events(&harness).iter().any(|event| matches!(
        event,
        Event::ToolBackgroundResult(result)
            if result.call_id.as_str() == "peer-internal-background"
    )));
    assert_eq!(
        harness.agent_runtime.agent_registry.agents[&cid]
            .execution
            .tools_in_flight,
        0
    );
    assert!(
        !harness
            .tool_routing
            .tool_runtime
            .pending_tools
            .contains_key("peer-internal-background")
    );
    assert!(
        !harness
            .tool_routing
            .tool_runtime
            .peer_internal_tool_agents
            .contains_key("peer-internal-background")
    );
    assert!(
        harness
            .tool_routing
            .tool_runtime
            .tombstones
            .completed_calls
            .contains("peer-internal-background")
    );
    assert!(
        !harness
            .tool_routing
            .tool_runtime
            .tool_turn
            .is_backgrounded(&"peer-internal-background".into())
    );
    assert!(
        !harness
            .tool_routing
            .tool_runtime
            .background_completion_targets
            .contains_key("peer-internal-background")
    );
    assert!(
        harness.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .iter()
            .all(|prompt| !prompt.is_activating_background_completion())
    );
    assert_eq!(default_agent_tree(&harness).nodes().len(), transcript_nodes);

    harness
        .handle_extension_event(
            "requester",
            TestProtocolItem::Message(TestMessage::Emit(tau_proto::Emit {
                event: Box::new(request(
                    "peer-internal-background-error",
                    "peer_background",
                    agent_id.clone(),
                )),
                persist: false,
            })),
        )
        .expect("background error fixture");
    harness.finish_prebuilt_internal_tool_error(tau_proto::ToolError {
        captured_output: None,
        presentation: Default::default(),
        call_id: "peer-internal-background-error".into(),
        tool_name: tau_proto::ToolName::new("peer_background"),
        tool_type: tau_proto::ToolType::Function,
        message: "failed".to_owned(),
        details: None,
        display: None,
        originator: extension_originator(),
    });
    assert!(event_log_events(&harness).iter().any(|event| matches!(
        event,
        Event::ToolBackgroundError(error)
            if error.call_id.as_str() == "peer-internal-background-error"
    )));
    assert_eq!(
        harness.agent_runtime.agent_registry.agents[&cid]
            .execution
            .tools_in_flight,
        0
    );
    assert!(
        !harness
            .tool_routing
            .tool_runtime
            .pending_tools
            .contains_key("peer-internal-background-error")
    );
    assert!(
        !harness
            .tool_routing
            .tool_runtime
            .background_completion_targets
            .contains_key("peer-internal-background-error")
    );
    assert_eq!(default_agent_tree(&harness).nodes().len(), transcript_nodes);

    harness
        .handle_extension_event(
            "requester",
            TestProtocolItem::Message(TestMessage::Emit(tau_proto::Emit {
                event: Box::new(request(
                    "peer-internal-background-unload",
                    "peer_background",
                    agent_id,
                )),
                persist: false,
            })),
        )
        .expect("background unload fixture");
    harness.remove_agent(&cid);
    assert!(event_log_events(&harness).iter().any(|event| matches!(
        event,
        Event::ToolBackgroundError(error)
            if error.call_id.as_str() == "peer-internal-background-unload"
    )));
    assert!(!event_log_events(&harness).iter().any(|event| matches!(
        event,
        Event::ToolError(error)
            if error.call_id.as_str() == "peer-internal-background-unload"
    )));
    assert!(
        !harness
            .tool_routing
            .tool_runtime
            .pending_tools
            .contains_key("peer-internal-background-unload")
    );
    assert!(
        harness
            .tool_routing
            .tool_runtime
            .tombstones
            .completed_calls
            .contains("peer-internal-background-unload")
    );
}

/// Historical subscription replays the stable durable publisher without
/// re-entering request routing or producing any second outcome.
#[test]
fn durable_request_replay_is_observation_only() {
    let tmp = TempDir::new().expect("tempdir");
    let mut harness = quiet_provider_harness(tmp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "run-local-requester",
        "stable-requester",
        tau_proto::ClientKind::Provider,
    );
    let cid = ensure_test_user_agent(&mut harness);
    let agent_id = durable_agent_id_for_conversation(&harness, &cid);
    harness
        .handle_extension_event(
            "run-local-requester",
            TestProtocolItem::Message(TestMessage::Emit(tau_proto::Emit {
                event: Box::new(request("replayed-request", "missing", agent_id)),
                persist: true,
            })),
        )
        .expect("commit durable request");
    let before = committed_request_family(&harness, "replayed-request").len();

    let routed = connect_test_client(&mut harness, "late-ui", tau_proto::ClientKind::Ui);
    harness
        .complete_subscription(
            &crate::test_connection_id("late-ui"),
            vec![EventSelector::Exact(tau_proto::EventName::TOOL_REQUEST)],
            Vec::new(),
        )
        .expect("subscribe to request history");
    drive_harness_until_history_complete(&mut harness);
    let routed = routed.lock().expect("routed events");
    assert!(routed.iter().any(|routed| {
        routed.source_id.is_none()
            && matches!(
                &routed.frame,
                HarnessOutputMessage::Deliver(delivery)
                    if delivery.replay
                        && matches!(
                            delivery.event.as_ref(),
                            Event::ToolRequest(request)
                                if request.call_id.as_str() == "replayed-request"
                        )
            )
    }));
    assert_eq!(
        committed_request_family(&harness, "replayed-request").len(),
        before
    );
}

/// UI admission remains default-deny for tool requests rather than inheriting
/// configured extension routing authority from a claimed client kind.
#[test]
fn ui_cannot_publish_tool_request() {
    let tmp = TempDir::new().expect("tempdir");
    let mut harness = quiet_provider_harness(tmp.path()).expect("harness");
    let _routed = connect_test_client(&mut harness, "ui", tau_proto::ClientKind::Ui);
    let cid = ensure_test_user_agent(&mut harness);
    let agent_id = durable_agent_id_for_conversation(&harness, &cid);

    harness
        .handle_client_message(
            &crate::test_connection_id("ui"),
            tau_proto::HarnessInputMessage::emit_with_persist(
                request("ui-request", "missing", agent_id),
                false,
            ),
        )
        .expect("reject UI request");

    assert!(committed_request_family(&harness, "ui-request").is_empty());
}

/// Ordinary interception may replace or drop peer requests; only the final
/// committed same-name payload reaches downstream routing.
#[test]
fn request_interception_replace_and_drop_control_downstream_work() {
    let tmp = TempDir::new().expect("tempdir");
    let mut harness = quiet_provider_harness(tmp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "requester",
        "configured-requester",
        tau_proto::ClientKind::Tool,
    );
    connect_test_tool(&mut harness, "interceptor");
    harness
        .handle_extension_event(
            "interceptor",
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(tau_proto::EventName::TOOL_REQUEST)],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("intercept requests");
    let cid = ensure_test_user_agent(&mut harness);
    let agent_id = durable_agent_id_for_conversation(&harness, &cid);

    harness
        .handle_extension_event(
            "requester",
            TestProtocolItem::Message(TestMessage::Emit(tau_proto::Emit {
                event: Box::new(request("replace-original", "original", agent_id.clone())),
                persist: false,
            })),
        )
        .expect("park replace request");
    harness
        .handle_extension_event(
            "interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(Some(Box::new(request(
                    "replace-final",
                    "replacement",
                    agent_id.clone(),
                )))),
            })),
        )
        .expect("commit replacement");
    assert!(committed_request_family(&harness, "replace-original").is_empty());
    assert!(matches!(
        committed_request_family(&harness, "replace-final").first(),
        Some((Some(source), Event::ToolRequest(request)))
            if source == "requester" && request.tool_name.as_str() == "replacement"
    ));
    assert!(
        harness
            .tool_routing
            .tool_runtime
            .tombstones
            .completed_calls
            .contains("replace-final")
    );

    harness
        .handle_extension_event(
            "requester",
            TestProtocolItem::Message(TestMessage::Emit(tau_proto::Emit {
                event: Box::new(request("dropped-request", "missing", agent_id.clone())),
                persist: false,
            })),
        )
        .expect("park dropped request");
    harness
        .handle_extension_event(
            "interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Drop,
            })),
        )
        .expect("drop request");
    assert!(committed_request_family(&harness, "dropped-request").is_empty());
    assert!(
        !harness
            .tool_routing
            .tool_runtime
            .pending_tools
            .contains_key("dropped-request")
    );

    harness
        .handle_extension_event(
            "requester",
            TestProtocolItem::Message(TestMessage::Emit(tau_proto::Emit {
                event: Box::new(request("wrong-name-original", "missing", agent_id)),
                persist: false,
            })),
        )
        .expect("park wrong-name replacement");
    harness
        .handle_extension_event(
            "interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(Some(Box::new(Event::ToolRejected(
                    tau_proto::ToolRejected {
                        call_id: "forged".into(),
                        tool_name: tau_proto::ToolName::new("forged"),
                        tool_type: tau_proto::ToolType::Function,
                        message: "forged".to_owned(),
                        originator: extension_originator(),
                    },
                )))),
            })),
        )
        .expect("fall back from wrong-name replacement");
    assert!(matches!(
        committed_request_family(&harness, "wrong-name-original").first(),
        Some((Some(source), Event::ToolRequest(_))) if source == "requester"
    ));
}

fn assert_peer_selection(h: &mut Harness, call: &str, name: &str, owner: Option<&str>) {
    let cid = ensure_test_user_agent(h);
    let agent = durable_agent_id_for_conversation(h, &cid);
    h.handle_extension_event(
        "requester",
        TestProtocolItem::Message(TestMessage::Emit(tau_proto::Emit {
            event: Box::new(request(call, name, agent)),
            persist: false,
        })),
    )
    .expect("peer request");
    let family = committed_request_family(h, call);
    if owner.is_some() {
        assert!(
            matches!(family.as_slice(),[(_,Event::ToolRequest(_)),(_,Event::ToolStarted(started))]
            if started.tool_name.as_str()==name && started.invocation_policy == Default::default()),
            "{family:?}"
        );
    } else {
        assert!(
            matches!(
                family.as_slice(),
                [
                    (_, Event::ToolRequest(_)),
                    (_, Event::ToolRejected(_)),
                    (_, Event::ProviderToolError(_)),
                    (_, Event::ToolError(_))
                ]
            ),
            "{family:?}"
        );
    }
    assert_eq!(
        h.tool_routing
            .tool_runtime
            .pending_tool_providers
            .get(call)
            .map(tau_proto::ConnectionId::as_str),
        owner
    );
}

#[test]
fn scoped_peer_selection_tracks_current_route_and_owner() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    connect_ready_configured_extension(
        &mut h,
        "requester",
        "requester",
        tau_proto::ClientKind::Tool,
    );
    register_asset_routes(&mut h);
    assert_peer_selection(&mut h, "shadowed", "generic_asset", None);
    let model: tau_proto::ModelId = "test/model".into();
    h.provider_runtime
        .model_routes
        .insert(model, crate::test_connection_id("requester"));
    assert_peer_selection(&mut h, "wrong-owner", "scoped_asset", None);
    select_asset_model(&mut h, "other/model");
    assert_peer_selection(&mut h, "wrong-scope", "scoped_asset", None);
    assert_peer_selection(&mut h, "fallback", "generic_asset", Some("assets"));
    h.shutdown().expect("shutdown");
}

#[test]
fn scoped_peer_selection_recognizes_projected_external_search() {
    for hosted in [false, true] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path()).expect("harness");
        connect_ready_configured_extension(
            &mut h,
            "requester",
            "requester",
            tau_proto::ClientKind::Tool,
        );
        connect_ready_configured_extension(&mut h, "web", "web", tau_proto::ClientKind::Tool);
        let model: tau_proto::ModelId = "test/model".into();
        let info = h
            .provider_runtime
            .model_info
            .get_mut(&model)
            .expect("model");
        if hosted {
            info.hosted_tool_capabilities.push(
                tau_proto::ProviderHostedToolCapability::WebSearch {
                    access_modes: vec![tau_proto::ProviderWebSearchAccess::Live],
                    supports_allowed_domains: true,
                    supports_context_size: true,
                },
            );
        } else {
            info.tags.push(tau_proto::ModelTag::new(
                tau_proto::StandaloneSearch::MODEL_TAG,
            ));
        }
        let native = tau_proto::StandaloneSearch::tool_name(&model.provider);
        for (name, owner, scope) in [
            (
                native.as_str(),
                h.provider_runtime.model_routes[&model].clone(),
                Some(model.provider.clone()),
            ),
            ("external_search", crate::test_connection_id("web"), None),
        ] {
            let mut tool = shared_test_tool_spec(name);
            tool.provider_scope = scope;
            tool.model_visible_name = Some(ToolName::new("web_search"));
            tool.tags.extend(
                [
                    tau_proto::WEB_SEARCH_TOOL_TAG,
                    tau_proto::WEB_PROVIDER_FILTER_DOMAIN_ENFORCEMENT_TAG,
                ]
                .map(tau_proto::ToolTag::new),
            );
            h.tool_routing.registry.register(&owner, tool);
        }
        let cid = ensure_test_user_agent(&mut h);
        let role = h.role_name_for_agent_id(&cid);
        for enabled in [false, true] {
            let config = h.config.available_roles.get_mut(&role).expect("role");
            config.enable_tools.push(ToolName::new("web_search"));
            config.web_tools = serde_json::from_value(serde_json::json!({
                "search":{"candidates":{
                    "native":{"kind":"model_provider","priority":10,"access":"live"},
                    "standalone":{"kind":"tool","tool":"codex_search_PROVIDER"},
                    "external":{"enable":enabled,"kind":"tool","tool":"external_search","priority":20}
                }},
                "fetch":{"candidates":{"off":{"enable":false}}}
            })).expect("policy");
            if enabled {
                let projected = h
                    .resolve_enabled_tool_spec_for_agent(
                        &ToolName::new("web_search_external"),
                        &cid,
                    )
                    .expect("projected search");
                assert_eq!(projected.name.as_str(), "external_search");
                assert_peer_selection(&mut h, "selected", "external_search", Some("web"));
            } else {
                assert_peer_selection(&mut h, "excluded", "external_search", None);
            }
        }
        h.shutdown().expect("shutdown");
    }
}
