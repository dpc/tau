//! A parked peer receive precedes UI cancellation in the publication FIFO.
//! Its delivery effects survive, but only cancellation owns the tool terminal.
use tau_proto::EventName;

use super::*;
use crate::event::HarnessCommand;
use crate::harness::subagents_tool::ExternalMessageToolCompletion;
use crate::harness::tests::main_agent::{review_request, seed_inbound_review};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scenario {
    Local,
    Sent,
    Predecessor,
    Retry,
    Draft,
    Outbound,
    Release,
    ReviewNotice,
    Configured,
    Exec,
}

impl Scenario {
    fn is_foreground(self) -> bool {
        !matches!(self, Self::Exec | Self::Configured)
    }
}

#[test]
fn parked_local_receive_yields_to_cancel() {
    exercise(Scenario::Local, false);
    exercise(Scenario::Local, true);
}

#[test]
fn parked_sent_preserves_cancel() {
    exercise(Scenario::Sent, false);
}

#[test]
fn receive_behind_unrelated_publication_yields_to_cancel() {
    exercise(Scenario::Predecessor, false);
}

#[test]
fn cancellation_survives_full_admission() {
    exercise(Scenario::Retry, false);
}

#[test]
fn configured_extension_receive_keeps_result() {
    exercise(Scenario::Configured, false);
}

#[test]
fn nested_receive_keeps_result() {
    exercise(Scenario::Exec, false);
}

#[test]
fn parked_draft_yields_to_cancel() {
    exercise(Scenario::Draft, false);
}

#[test]
fn parked_legacy_outbound_yields_to_cancel() {
    exercise(Scenario::Outbound, false);
}

#[test]
fn parked_release_yields_to_cancel() {
    exercise(Scenario::Release, false);
    exercise(Scenario::Release, true);
}

#[test]
fn parked_review_notice_yields_to_cancel() {
    exercise(Scenario::ReviewNotice, false);
    exercise(Scenario::ReviewNotice, true);
}

/// Pause after a real foreground start to insert a predecessor or enter
/// the legacy outbound path that new sends no longer take.
struct PausedMessage;
impl crate::InternalToolHandler for PausedMessage {
    fn tool_specs(&self) -> Vec<tau_proto::ToolSpec> {
        vec![shared_test_tool_spec("message")]
    }
    fn handles(&self, name: &ToolName) -> bool {
        name.as_str() == "message"
    }
    fn handle_event(
        &self,
        host: &mut crate::InternalToolHost<'_>,
        event: &Event,
    ) -> Result<(), HarnessError> {
        if let Event::ToolStarted(started) = event
            && let Some((cid, call, name)) = host.internal_started_call(started)
        {
            host.ensure_internal_tool_tracking(&cid, &call, &name);
        }
        Ok(())
    }
}

fn exercise(path: Scenario, reject: bool) {
    let td = TempDir::new().expect("state dir");
    let mut h = messaging::messaging(&td);
    // Startup can warn about missing user configuration. Only assert on
    // notices emitted by the scenario, not by the harness fixture.
    let startup_events = event_log_events(&h).len();
    if matches!(path, Scenario::Outbound | Scenario::Predecessor) {
        h.install_internal_tool_handlers(vec![Arc::new(PausedMessage)]);
    }
    h.config.accepted_harness_settings.startup.codemode = if path == Scenario::Exec {
        Codemode::ExecOnly
    } else {
        Codemode::Disabled
    }
    .into();
    let role = h.config.selected_role.clone();
    let main = h.main_agent_id().expect("main").clone();
    let worker_cid =
        h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), &role);
    let worker = durable_agent_id_for_conversation(&h, &worker_cid);
    let _ui = connect_test_client(&mut h, "ui", tau_proto::ClientKind::Ui);
    let _interceptor = connect_test_tool(&mut h, "probe");
    finish_test_agent_context_wait(&mut h, &main);
    finish_test_agent_context_wait(&mut h, &worker_cid);
    let review = matches!(path, Scenario::Release | Scenario::ReviewNotice);
    let (caller, recipient_id, tool, args, source) = if review {
        let mut request = review_request(
            &h,
            tau_proto::ExternalAgentMessageRecipient::Exact(worker.clone()),
        );
        request.delivery_delay = Some(Duration::MAX);
        let source = seed_inbound_review(&mut h, &request, Instant::now());
        let mut args = serde_json::json!({"reference":source});
        let tool = if path == Scenario::ReviewNotice {
            args["notice"] = "declined".into();
            "message_reject"
        } else {
            "message_release"
        };
        (main.clone(), worker.clone(), tool, args, Some(source))
    } else {
        let recipient = if matches!(path, Scenario::Draft | Scenario::Outbound) {
            "&offline-peer/@remote-worker".to_owned()
        } else {
            format!("&{}", h.session_runtime.current_session_id)
        };
        (
            worker.clone(),
            main.clone(),
            "message",
            serde_json::json!({"recipient_id":recipient,"message":"probe"}),
            None,
        )
    };
    let cid = h.agent_runtime.agent_registry.agent_routes[&caller].clone();
    intercept(&mut h, path);
    let call = start_tool(&mut h, path, &cid, &worker, tool, args);
    let foreground = path.is_foreground();
    assert_eq!(h.peer_messaging.reviews.len(), usize::from(review));
    assert_eq!(h.peer_messaging.pending_external_receive_acks.len(), 1);
    assert!(h.runtime_io.publication.pending_intercept.is_some());
    if foreground {
        cancel(&mut h, &cid, &caller, &call);
    }
    resolve(&mut h, path, reject, &call);
    let bus = event_log_events(&h);
    let notices: Vec<_> = bus
        .iter()
        .skip(startup_events)
        .filter_map(|e| {
            if let Event::HarnessNotice(n) = e {
                Some(n.message.as_str())
            } else {
                None
            }
        })
        .collect();
    let sent = |e: &Event| matches!(e, Event::AgentMessageSent(_));
    let received =
        |e: &Event| matches!(e, Event::AgentMessageReceived(m) if m.recipient_id == recipient_id);
    let terminal = |e: &Event| match e {
        Event::ProviderToolResult(r) if r.call_id == call => Some("result"),
        Event::ProviderToolError(r) if r.call_id == call => Some("error"),
        Event::ToolCancelled(r) if r.call_id == call => Some("cancel"),
        _ => None,
    };
    let winner = bus.iter().filter_map(terminal).collect::<Vec<_>>();

    assert_eq!(winner, [if foreground { "cancel" } else { "result" }]);
    let expect_sent = !reject
        && !matches!(
            path,
            Scenario::Draft | Scenario::Outbound | Scenario::Release | Scenario::ReviewNotice
        );
    assert_eq!(
        bus.iter().filter(|e| sent(e)).count(),
        usize::from(expect_sent)
    );
    assert_eq!(
        bus.iter().filter(|e| received(e)).count(),
        usize::from(!reject)
    );
    assert_eq!(
        h.peer_messaging
            .peer_input_rate
            .get(&recipient_id)
            .map_or(0, |r| r.len()),
        usize::from(!reject)
    );
    if reject {
        assert!(
            h.agent_runtime.agent_registry.agents[&recipient_id]
                .dispatch
                .pending_message_wakes
                .is_empty()
        );
    }
    let check = |h: &Harness| {
        if let Some(source) = &source {
            let store = &h.session_runtime.agent_store;
            assert_eq!(
                store.worker_peer_review_receipt(&worker, source),
                Some(!reject && path == Scenario::Release)
            );
            assert_eq!(
                store.worker_peer_review_notice(&worker, source),
                Some(!reject && path == Scenario::ReviewNotice)
            );
        }
        for id in [&worker, &main] {
            let journal = h
                .session_runtime
                .agent_store
                .snapshot_agent_events_for_test(id.as_str())
                .expect("agent journal");
            assert_eq!(
                journal.iter().filter(|r| sent(&r.event)).count(),
                usize::from(expect_sent && id == &caller)
            );
            assert_eq!(
                journal.iter().filter(|r| received(&r.event)).count(),
                usize::from(!reject && id == &recipient_id)
            );
            if id == &recipient_id && (!review || reject) {
                assert_eq!(
                    journal
                        .iter()
                        .filter(|r| matches!(r.event, Event::AgentActivationQueued(_)))
                        .count(),
                    usize::from(!reject)
                );
            }
            let durable = journal
                .iter()
                .filter_map(|r| terminal(&r.event))
                .collect::<Vec<_>>();
            if foreground && id == &caller {
                assert_eq!(durable, winner);
                assert_eq!(
                    journal
                        .iter()
                        .filter_map(|r| match &r.event {
                            Event::AgentToolTerminalClassified(c) => Some(&c.cause),
                            _ => None,
                        })
                        .collect::<Vec<_>>(),
                    [&tau_proto::ToolTerminalCause::LifecycleTeardown]
                );
            } else {
                assert!(durable.is_empty());
            }
        }
    };
    check(&h);
    assert!(h.peer_messaging.reviews.is_empty());
    assert!(h.peer_messaging.pending_external_receive_acks.is_empty());
    assert!(h.runtime_io.publication.deferred.is_empty());
    assert!(h.runtime_io.publication.pending_intercept.is_none());
    assert!(!h.tool_terminal_has_open_durable_owner(&cid, &call));
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_cancel
            .is_none()
    );
    let rt = &h.tool_routing.tool_runtime;
    assert!(!rt.tool_agents.contains_key(&call));
    assert!(!rt.peer_internal_tool_agents.contains_key(&call));
    assert!(!rt.pending_tools.contains_key(&call));
    assert!(!rt.pending_terminal_observations.contains_key(&call));
    assert!(!rt.retained_terminals.contains_key(&call));
    h.shutdown().expect("shutdown");
    drop(h);
    let mut h =
        quiet_provider_harness_with_start_reason(td.path(), tau_proto::SessionStartReason::Resume)
            .expect("cold resume");
    check(&h);
    assert!(!h.tool_terminal_has_open_durable_owner(&cid, &call));
    h.shutdown().expect("shutdown resumed harness");
    if path == Scenario::Retry {
        // Generic admission diagnostics still report the injected failure.
        assert!(
            matches!(notices.as_slice(), [only] if only.contains("tool.cancelled")
                && only.contains("semantic persistence admission is full")),
            "{notices:?}"
        );
    } else {
        assert!(notices.is_empty(), "{notices:?}");
    }
}

fn intercept(h: &mut Harness, path: Scenario) {
    let mut events = vec![if path == Scenario::Predecessor {
        EventName::UI_PROMPT_DRAFT
    } else {
        EventName::AGENT_MESSAGE_RECEIVED
    }];
    match path {
        Scenario::Sent => events.push(EventName::AGENT_MESSAGE_SENT),
        Scenario::Retry => events.push(EventName::TOOL_CANCELLED),
        _ => {}
    }
    let selectors = events.into_iter().map(EventSelector::Exact).collect();
    h.handle_extension_event(
        "probe",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors,
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");
}

fn start_tool(
    h: &mut Harness,
    path: Scenario,
    cid: &AgentId,
    worker: &AgentId,
    tool: &str,
    args: serde_json::Value,
) -> ToolCallId {
    h.dispatch_prompt_for_agent(cid, PendingPrompt::user("send it".into()))
        .expect("dispatch prompt");
    let prompt = read_nth_prompt_created(h, 0);
    if path.is_foreground() {
        assert!(
            prompt.tools.iter().any(|spec| spec.name.as_str() == tool),
            "{tool}"
        );
    }
    let call: ToolCallId = "local-message".into();
    if path == Scenario::Configured {
        connect_ready_configured_extension(
            h,
            "requester",
            "configured-requester",
            tau_proto::ClientKind::Core,
        );
        let request = tau_proto::ToolRequest {
            call_id: call.clone(),
            tool_name: ToolName::new("message"),
            tool_type: tau_proto::ToolType::Function,
            arguments: tau_proto::json_to_cbor(&args),
            agent_id: worker.clone(),
            originator: tau_proto::PromptOriginator::Extension {
                name: tau_proto::ExtensionName::parse("configured-requester")
                    .expect("extension name"),
                query_id: "q".into(),
            },
        };
        h.handle_extension_event(
            "requester",
            TestProtocolItem::Message(TestMessage::Emit(tau_proto::Emit {
                event: Box::new(Event::ToolRequest(request)),
                persist: false,
            })),
        )
        .expect("configured tool request");
        assert!(
            h.tool_routing
                .tool_runtime
                .peer_internal_tool_agents
                .contains_key(&call)
        );
        assert!(h.live_message_call_owner(&call).is_none());
    } else if path == Scenario::Exec {
        let recipient = args["recipient_id"].as_str().expect("recipient");
        batch(
            h,
            &prompt,
            &[(
                "outer",
                "main",
                &format!(
                    "await tools.message(recipient_id='{recipient}',message='probe')\nprint('ok', end='')"
                ),
            )],
        );
        lock_loss::pump_until(h, |h| {
            !h.peer_messaging.pending_external_receive_acks.is_empty()
        });
    } else {
        h.handle_provider_response_finished(provider_tool_response(
            &prompt,
            call.as_str(),
            tool,
            tau_proto::json_to_cbor(&args),
        ))
        .expect("provider tool call");
    }
    let call = event_log_events(h)
        .into_iter()
        .find_map(|e| match e {
            Event::ToolStarted(s) if s.tool_name.as_str() == tool => Some(s.call_id),
            _ => None,
        })
        .expect("tool started");

    if path == Scenario::Outbound {
        h.retain_outbound_review(
            worker.clone(),
            "offline-peer".parse().expect("session"),
            tau_proto::ExternalAgentMessageRecipient::Exact(
                "remote-worker".parse().expect("agent"),
            ),
            None,
            "legacy".parse().expect("message id"),
            None,
            "probe".to_owned().into(),
            ExternalMessageToolCompletion {
                conversation_id: cid.clone(),
                session_generation: h.session_runtime.current_session_generation,
                call_id: call.clone(),
                tool_name: ToolName::new(tool),
                tool_type: tau_proto::ToolType::Function,
                details: CborValue::Null,
            },
            None,
            Instant::now(),
        )
        .expect("hold outbound message");
    } else if path == Scenario::Predecessor {
        h.publish_event(None, draft_event("unrelated"));
        h.publish_peer_entrypoint_message_from_agent(
            cid,
            "probe".to_owned().into(),
            call.clone(),
            ToolName::new(tool),
            tau_proto::ToolType::Function,
            Default::default(),
            None,
        )
        .expect("queue receive");
        assert!(
            h.runtime_io
                .publication
                .deferred
                .iter()
                .any(|p| matches!(p.event(), Event::AgentMessageReceived(_)))
        );
    }
    call
}

fn cancel(h: &mut Harness, cid: &AgentId, caller: &AgentId, call: &ToolCallId) {
    h.handle_client_event(
        "ui",
        TestProtocolItem::Event(Event::UiCancelPrompt(tau_proto::UiCancelPrompt {
            session_id: h.session_runtime.current_session_id.clone(),
            target_agent_id: Some(caller.clone()),
            agent_prompt_id: None,
        })),
    )
    .expect("cancel prompt");

    assert!(
        h.agent_runtime.agent_registry.agents[cid]
            .dispatch
            .pending_cancel
            .is_some()
    );
    assert!(h.tool_terminal_has_open_durable_owner(cid, call));
    assert_eq!(h.live_message_call_owner(call), Some(cid));
    assert!(
        h.runtime_io
            .publication
            .deferred
            .iter()
            .any(|p| matches!(p.event(), Event::ToolCancelled(c) if &c.call_id == call))
    );
}

fn resolve(h: &mut Harness, path: Scenario, reject: bool, call: &ToolCallId) {
    let reply = |h: &mut Harness, action| {
        h.handle_extension_event(
            "probe",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply { action })),
        )
        .expect("resolve interception")
    };
    reply(
        h,
        if reject {
            InterceptAction::Drop
        } else {
            InterceptAction::Pass(None)
        },
    );

    if matches!(path, Scenario::Sent | Scenario::Retry) {
        assert!(h.runtime_io.publication.pending_intercept.is_some());
        if path == Scenario::Retry {
            reject_next_semantic_admission(h);
        }
        reply(h, InterceptAction::Pass(None));
        if path == Scenario::Retry {
            assert!(
                h.tool_routing
                    .tool_runtime
                    .retained_terminals
                    .contains_key(call)
            );
            h.session_runtime
                .persistence_owner
                .as_ref()
                .expect("persistence owner")
                .signal_capacity_ready_for_test();
            h.handle_runtime_event(
                HarnessEvent::Command(HarnessCommand::SemanticPersistenceProgress),
                &mut 0,
            )
            .expect("retry cancellation");
        }
    }
    if path == Scenario::Exec {
        assert_snippet_result(h, "ok");
    }
}
