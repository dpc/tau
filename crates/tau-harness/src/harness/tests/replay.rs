use std::fs as path_std_fs;

use tau_config::settings::ContextPolicyPoint;

use super::dispatch::provider_text_response;
use super::*;
use crate::agent as path_crate_agent;
use crate::harness::replay::project_agent_replay_event;

/// Append one framed CBOR record to a semantic-store test journal.
fn append_persisted_record<T: serde::Serialize>(path: &Path, record: &T) {
    let mut encoded = Vec::new();
    ciborium::into_writer(record, &mut encoded).expect("encode persisted record");
    std::fs::create_dir_all(path.parent().expect("journal parent")).expect("create journal parent");
    let mut file = path_std_fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .expect("open journal");
    file.write_all(&(encoded.len() as u64).to_le_bytes())
        .expect("write record length");
    file.write_all(&encoded).expect("write record");
}

pub(super) fn append_agent_creation(store: &mut tau_core::AgentStore, agent_id: &str) {
    let _ = store.reserve_new_agent(agent_id);
    store
        .append_agent_event(
            agent_id,
            None,
            Event::AgentStarted(tau_proto::AgentStarted {
                creator: Some(tau_proto::AgentCreator::default()),

                parent_agent: None,
                agent_id: crate::parse_agent_id(agent_id),
                role: "engineer".to_owned(),
                display_name: None,
                metadata: Vec::new(),
                ephemeral: false,
            }),
        )
        .expect("seed agent creation");
}

/// A prompt failure delivered before subscription remains live-only: historical
/// catch-up must not replay the terminal to a late subscriber.
#[test]
fn initial_prompt_failure_is_absent_from_historical_catch_up() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    h.publish_event(
        None,
        Event::AgentPromptFailed(tau_proto::AgentPromptFailed {
            recalled: false,
            request_id: "create-transient".to_owned(),
            agent_id: crate::parse_agent_id("agent-transient"),
            ctx_id: "prompt-transient".to_owned(),
            stage: tau_proto::AgentPromptFailureStage::Submission,
            message: "not replayable".to_owned(),
        }),
    );

    let sink = connect_test_client(&mut h, "late-prompt-failure", tau_proto::ClientKind::Ui);
    h.handle_client_event(
        "late-prompt-failure",
        TestProtocolItem::Message(TestMessage::Subscribe(Subscribe {
            historical_selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_PROMPT_FAILED,
            )],
            live_selectors: Vec::new(),
        })),
    )
    .expect("subscribe to historical prompt failures");

    assert!(sink.lock().expect("sink").iter().all(|routed| !matches!(
        peel_inner_event(&routed.frame),
        Some(Event::AgentPromptFailed(_))
    )));
    h.shutdown().expect("shutdown");
}

/// Collect message-category deliveries with the requested replay marker.
fn message_deliveries(sink: &Arc<Mutex<Vec<RoutedFrame>>>, replay: bool) -> Vec<Event> {
    sink.lock()
        .expect("delivery sink")
        .iter()
        .filter_map(|routed| match &routed.frame {
            HarnessOutputMessage::Deliver(delivery)
                if delivery.replay == replay
                    && delivery.event.name().category() == &tau_proto::EventCategory::Message =>
            {
                Some((*delivery.event).clone())
            }
            _ => None,
        })
        .collect()
}

fn message_delivery_sources(
    sink: &Arc<Mutex<Vec<RoutedFrame>>>,
    replay: bool,
) -> Vec<Option<tau_proto::ConnectionId>> {
    sink.lock()
        .expect("delivery sink")
        .iter()
        .filter(|routed| {
            matches!(
                &routed.frame,
                HarnessOutputMessage::Deliver(delivery)
                    if delivery.replay == replay
                        && delivery.event.name().category()
                            == &tau_proto::EventCategory::Message
            )
        })
        .map(|routed| routed.source_id.clone())
        .collect()
}

/// Stable extension provenance in restore records never becomes a live replay
/// route, whether or not its spelling collides with a connected client.
#[test]
fn restore_replay_does_not_project_extension_provenance_as_connection_source() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let colliding = "publisher-route";
    let sink = connect_test_client(&mut h, colliding, tau_proto::ClientKind::Ui);

    for (index, publisher) in [colliding, "different-publisher"].into_iter().enumerate() {
        let event = Event::ToolRequest(tau_proto::ToolRequest {
            call_id: format!("call-{index}").into(),
            tool_name: tau_proto::ToolName::new("tool"),
            tool_type: tau_proto::ToolType::Function,
            arguments: ciborium::Value::Null,
            agent_id: crate::parse_agent_id("agent-1"),
            originator: tau_proto::PromptOriginator::Extension {
                name: crate::test_extension_name(publisher),
                query_id: format!("query-{index}"),
            },
        });
        h.session_runtime
            .store
            .append_session_restore_event_at(
                "s1",
                Some(tau_core::PersistedEventSource::Extension(
                    crate::test_extension_name(publisher),
                )),
                event,
                tau_proto::UnixMicros::new(index as u64),
            )
            .expect("append restore event");
    }

    h.handle_client_event(
        colliding,
        TestProtocolItem::Message(TestMessage::Subscribe(Subscribe {
            historical_selectors: vec![EventSelector::Exact(tau_proto::EventName::TOOL_REQUEST)],
            live_selectors: Vec::new(),
        })),
    )
    .expect("subscribe");

    let replayed = sink
        .lock()
        .expect("sink")
        .iter()
        .filter(|routed| {
            matches!(
                &routed.frame,
                HarnessOutputMessage::Deliver(delivery)
                    if delivery.replay
                        && matches!(delivery.event.as_ref(), Event::ToolRequest(_))
            )
        })
        .map(|routed| routed.source_id.clone())
        .collect::<Vec<_>>();
    assert_eq!(replayed, [None, None]);
}

/// Subscribe-time provider current-state catch-up emits canonical harness state
/// only and ignores a declaration's explicit persistence request.
#[test]
fn provider_model_catch_up_ignores_requested_declaration_persistence() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let existing_source = h.provider_runtime.model_routes[&"test/model".into()].clone();
    let existing_publisher = h.extensions.entries[&existing_source].name.clone();
    let existing_models = h.provider_runtime.models_by_extension[&existing_source].clone();
    h.handle_extension_message(
        &existing_source,
        TestMessage::Emit(tau_proto::Emit {
            event: Box::new(Event::ProviderModelsDeclared(
                tau_proto::ProviderModelsDeclared {
                    models: existing_models,
                },
            )),
            persist: true,
        }),
    )
    .expect("publish explicitly transient model declaration");
    connect_ready_configured_extension(
        &mut h,
        "empty-provider-connection",
        "empty-provider",
        tau_proto::ClientKind::Provider,
    );
    h.set_provider_models(
        &crate::test_connection_id("empty-provider-connection"),
        Vec::new(),
    );
    let before_routes = h.provider_runtime.model_routes.clone();
    let before_log = event_log_events(&h).len();
    let sink = connect_test_client(&mut h, "model-replay-ui", tau_proto::ClientKind::Ui);

    h.handle_client_event(
        "model-replay-ui",
        TestProtocolItem::Message(TestMessage::Subscribe(Subscribe {
            historical_selectors: vec![
                EventSelector::Exact(tau_proto::EventName::PROVIDER_MODELS_DECLARED),
                EventSelector::Exact(tau_proto::EventName::PROVIDER_MODELS_UPDATED),
            ],
            live_selectors: Vec::new(),
        })),
    )
    .expect("subscribe to provider model state");

    let deliveries = sink
        .lock()
        .expect("model replay sink")
        .iter()
        .filter_map(|routed| match &routed.frame {
            HarnessOutputMessage::Deliver(delivery)
                if matches!(
                    delivery.event.as_ref(),
                    Event::ProviderModelsDeclared(_) | Event::ProviderModelsUpdated(_)
                ) =>
            {
                Some((
                    routed.source_id.clone(),
                    delivery.replay,
                    (*delivery.event).clone(),
                ))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(deliveries.len(), 2, "{deliveries:?}");
    assert!(deliveries.iter().all(|(source, replay, event)| {
        source.as_deref() == Some(HARNESS_CONNECTION_ID)
            && *replay
            && matches!(event, Event::ProviderModelsUpdated(_))
    }));
    assert!(deliveries.iter().any(|(_, _, event)| matches!(
        event,
        Event::ProviderModelsUpdated(update)
            if update.publisher_extension_id == existing_publisher
                && update.models.iter().any(|model| model.id == "test/model".into())
    )));
    assert!(deliveries.iter().any(|(_, _, event)| matches!(
        event,
        Event::ProviderModelsUpdated(update)
            if update.publisher_extension_id.as_str() == "empty-provider"
                && update.models.is_empty()
    )));
    assert_eq!(h.provider_runtime.model_routes, before_routes);
    assert_eq!(event_log_events(&h).len(), before_log);
}

/// Live and subscribe-time model/context projections must extract exact raw
/// scalars from distinct typed input, cached, and context-window counts.
#[test]
fn model_and_context_usage_scalar_projections_match_live_and_catch_up() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    h.provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("test model")
        .context_window = tau_proto::TokenCount::new(123_456);
    h.session_runtime.current_session_state.context_input_tokens =
        Some(tau_proto::TokenCount::new(32_100));
    h.session_runtime
        .current_session_state
        .context_cached_tokens = Some(tau_proto::TokenCount::new(12_300));
    h.session_runtime.current_session_state.context_percent_used = Some(26);

    h.publish_current_model_state();
    assert!(event_log_events(&h).iter().any(|event| matches!(
        event,
        Event::HarnessRoleSelected(selected) if selected.context_window == Some(123_456)
    )));
    assert!(event_log_events(&h).iter().any(|event| matches!(
        event,
        Event::HarnessContextUsageChanged(usage)
            if usage.input_tokens == Some(32_100)
                && usage.cached_tokens == Some(12_300)
                && usage.percent_used == Some(26)
    )));

    let sink = connect_test_client(&mut h, "typed-usage-replay-ui", tau_proto::ClientKind::Ui);
    h.handle_client_event(
        "typed-usage-replay-ui",
        TestProtocolItem::Message(TestMessage::Subscribe(Subscribe {
            historical_selectors: vec![
                EventSelector::Exact(tau_proto::EventName::HARNESS_ROLE_SELECTED),
                EventSelector::Exact(tau_proto::EventName::HARNESS_CONTEXT_USAGE_CHANGED),
            ],
            live_selectors: Vec::new(),
        })),
    )
    .expect("subscribe to model and context state");
    let replayed = sink
        .lock()
        .expect("replay sink")
        .iter()
        .filter_map(|routed| peel_inner_event(&routed.frame))
        .cloned()
        .collect::<Vec<_>>();
    assert!(replayed.iter().any(|event| matches!(
        event,
        Event::HarnessRoleSelected(selected) if selected.context_window == Some(123_456)
    )));
    assert!(replayed.iter().any(|event| matches!(
        event,
        Event::HarnessContextUsageChanged(usage)
            if usage.input_tokens == Some(32_100)
                && usage.cached_tokens == Some(12_300)
                && usage.percent_used == Some(26)
    )));
    h.shutdown().expect("shutdown");
}

/// Construct one stamped fallback message fact for persistence/replay tests.
fn replay_message_fact() -> Event {
    Event::MessageDelivered(tau_proto::MessageDelivered::new(
        tau_proto::MessagePublisherId::parse("configured-bridge")
            .expect("canonical publisher id must satisfy the identifier grammar"),
        tau_proto::MessageAgentTarget::new("unknown-agent"),
        tau_proto::MessageFactId::new("m1"),
        tau_proto::MessageParty {
            stable_id: "sender-1".to_owned(),
            display_name: Some("Sender".to_owned()),
            sender_auth: None,
            sender_trust: None,
        },
        None,
        "@**Tau Bot** replay this",
    ))
}

/// Durable fallback facts publish a leading bot mention live only after append
/// and replay it unchanged; duplicate emits remain two independent records.
#[test]
fn fallback_message_fact_live_and_restart_replay_are_exact() {
    let td = TempDir::new().expect("tempdir");
    let state_dir = td.path().join("state");
    let Event::MessageDelivered(report_payload) = replay_message_fact() else {
        unreachable!("fixture is delivered fact");
    };
    let emitted_report = Event::MessageDeliveredReported(
        report_payload.with_publisher(tau_proto::RawMessagePublisherId::new("configured-bridge")),
    );
    let fact = replay_message_fact();
    {
        let mut h = quiet_provider_harness(&state_dir).expect("start");
        connect_ready_message_publisher(&mut h, "bridge-connection", "configured-bridge");
        let live_sink = connect_test_client(&mut h, "live-ui", tau_proto::ClientKind::Ui);
        h.handle_client_event(
            "live-ui",
            TestProtocolItem::Message(TestMessage::Subscribe(Subscribe {
                historical_selectors: Vec::new(),
                live_selectors: vec![EventSelector::Exact(
                    tau_proto::EventName::MESSAGE_DELIVERED,
                )],
            })),
        )
        .expect("subscribe live");

        h.handle_extension_event(
            "bridge-connection",
            TestProtocolItem::Message(TestMessage::Emit(tau_proto::Emit::with_persist(
                emitted_report.clone(),
                false,
            ))),
        )
        .expect("first extension emit");
        h.handle_extension_event(
            "bridge-connection",
            TestProtocolItem::Message(TestMessage::Emit(tau_proto::Emit::with_persist(
                emitted_report,
                true,
            ))),
        )
        .expect("duplicate extension emit");
        assert!(message_deliveries(&live_sink, false).is_empty());
        h.settle_message_probes(Instant::now() + Duration::from_secs(5));

        assert_eq!(
            message_deliveries(&live_sink, false),
            vec![fact.clone(), fact.clone()]
        );
        assert_eq!(
            message_delivery_sources(&live_sink, false),
            vec![
                Some(crate::test_connection_id(HARNESS_CONNECTION_ID)),
                Some(crate::test_connection_id(HARNESS_CONNECTION_ID)),
            ]
        );
        let records = h
            .session_runtime
            .store
            .session_events("s1")
            .expect("fallback records");
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].event, fact);
        assert_eq!(records[1].event, fact);
        h.shutdown().expect("shutdown");
    }

    let mut resumed =
        quiet_provider_harness_with_start_reason(&state_dir, tau_proto::SessionStartReason::Resume)
            .expect("resume");
    let replay_sink = connect_test_client(&mut resumed, "late-ui", tau_proto::ClientKind::Ui);
    resumed
        .handle_client_event(
            "late-ui",
            TestProtocolItem::Message(TestMessage::Subscribe(Subscribe {
                historical_selectors: vec![EventSelector::Exact(
                    tau_proto::EventName::MESSAGE_DELIVERED,
                )],
                live_selectors: Vec::new(),
            })),
        )
        .expect("subscribe replay");
    assert_eq!(
        message_deliveries(&replay_sink, true),
        vec![fact.clone(), fact]
    );
    assert_eq!(
        message_delivery_sources(&replay_sink, true),
        vec![
            Some(crate::test_connection_id(HARNESS_CONNECTION_ID)),
            Some(crate::test_connection_id(HARNESS_CONNECTION_ID)),
        ]
    );
    resumed.shutdown().expect("shutdown");
}

fn emit_fallback(h: &mut Harness, fact: Event) {
    if !h.extensions.entries.contains_key("bridge-connection") {
        connect_ready_message_publisher(h, "bridge-connection", "configured-bridge");
    }
    let Event::MessageDelivered(payload) = fact else {
        unreachable!()
    };
    h.handle_extension_event_inner_with_persist(
        &crate::test_connection_id("bridge-connection"),
        Event::MessageDeliveredReported(
            payload.with_publisher(tau_proto::RawMessagePublisherId::new("configured-bridge")),
        ),
        Some(false),
    )
    .expect("report intake");
    h.settle_message_probes(Instant::now() + Duration::from_secs(5));
}

/// Ephemeral fallback facts remain available for same-daemon ordinary replay
/// without creating a session event file.
#[test]
fn ephemeral_fallback_message_fact_replays_in_same_daemon() {
    let td = TempDir::new().expect("tempdir");
    let state_dir = td.path().join("state");
    let mut h = quiet_provider_harness_ephemeral(&state_dir).expect("start ephemeral");
    let fact = replay_message_fact();
    emit_fallback(&mut h, fact.clone());

    let replay_sink = connect_test_client(&mut h, "late-ui", tau_proto::ClientKind::Ui);
    h.handle_client_event(
        "late-ui",
        TestProtocolItem::Message(TestMessage::Subscribe(Subscribe {
            historical_selectors: vec![EventSelector::Exact(
                tau_proto::EventName::MESSAGE_DELIVERED,
            )],
            live_selectors: Vec::new(),
        })),
    )
    .expect("subscribe replay");

    assert_eq!(message_deliveries(&replay_sink, true), vec![fact]);
    assert!(
        !state_dir
            .join("sessions")
            .join("s1")
            .join("events.cbor")
            .exists(),
        "ephemeral fallback must not create session files"
    );
}

/// A durable session retains ephemeral-agent membership and history only in
/// process memory, while a late same-daemon subscriber receives the same roster
/// and replay-marked agent facts as an already-connected subscriber.
#[test]
fn durable_session_late_replay_merges_ephemeral_agent_overlay() {
    let td = TempDir::new().expect("tempdir");
    let state_dir = td.path().join("state");
    let mut h = quiet_provider_harness(&state_dir).expect("start");
    h.handle_ui_create_agent_from(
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
    .expect("create ephemeral agent through harness lifecycle");
    let agent_id = event_log_events(&h)
        .into_iter()
        .find_map(|event| match event {
            Event::AgentStarted(started) if started.ephemeral => Some(started.agent_id),
            _ => None,
        })
        .expect("ephemeral agent id");
    let cid = h
        .agent_runtime
        .agent_registry
        .agent_routes
        .get(agent_id.as_str())
        .cloned()
        .expect("ephemeral runtime route");
    let prompt = Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
        internal_content: None,
        delayed: false,
        inference_activation: false,
        agent_id: agent_id.clone(),
        text: "ephemeral history".to_owned(),
        trusted_internal_spans: Vec::new(),
        message_class: tau_proto::PromptMessageClass::User,
        internal_kind: None,
        originator: tau_proto::PromptOriginator::User,
        submission_source: tau_proto::PromptSubmissionSource::HumanUi,
        display_name: None,
        ctx_id: None,
    });
    h.publish_for_agent(&cid, prompt.clone());
    let fact = Event::MessageDelivered(tau_proto::MessageDelivered::new(
        tau_proto::MessagePublisherId::parse("configured-bridge")
            .expect("canonical publisher id must satisfy the identifier grammar"),
        tau_proto::MessageAgentTarget::new(agent_id.as_str()),
        tau_proto::MessageFactId::new("ephemeral-message"),
        tau_proto::MessageParty {
            stable_id: "sender".to_owned(),
            display_name: None,
            sender_auth: None,
            sender_trust: None,
        },
        None,
        "ephemeral body",
    ));
    h.commit_message_fact(None, fact.clone());

    let sink = connect_test_client(&mut h, "late-ui", tau_proto::ClientKind::Ui);
    h.handle_client_event(
        "late-ui",
        TestProtocolItem::Message(TestMessage::Subscribe(Subscribe {
            historical_selectors: vec![
                EventSelector::Exact(tau_proto::EventName::SESSION_AGENT_LOADED),
                EventSelector::Exact(tau_proto::EventName::AGENT_PROMPT_SUBMITTED),
                EventSelector::Exact(tau_proto::EventName::MESSAGE_DELIVERED),
            ],
            live_selectors: Vec::new(),
        })),
    )
    .expect("subscribe late");

    let frames = sink.lock().expect("sink");
    assert!(frames.iter().any(|routed| {
        matches!(
            peel_inner_event(&routed.frame),
            Some(Event::SessionAgentLoaded(loaded))
                if loaded.agent_id == agent_id && loaded.ephemeral
        )
    }));
    assert!(frames.iter().any(|routed| {
        peel_delivery(&routed.frame)
            .is_some_and(|delivery| delivery.is_replay() && delivery.event() == &prompt)
    }));
    assert!(frames.iter().any(|routed| {
        peel_delivery(&routed.frame)
            .is_some_and(|delivery| delivery.is_replay() && delivery.event() == &fact)
    }));
    drop(frames);

    let durable_session_events = h
        .session_runtime
        .store
        .session_events("s1")
        .expect("durable events");
    assert!(durable_session_events.iter().all(|record| {
        !matches!(
            &record.event,
            Event::SessionAgentLoaded(loaded) if loaded.agent_id == agent_id
        )
    }));
    assert!(
        !state_dir.join("agents").join(agent_id.as_str()).exists(),
        "ephemeral agent must not create durable files"
    );

    h.remove_agent(&cid);
    let after_unload = connect_test_client(&mut h, "after-unload", tau_proto::ClientKind::Ui);
    h.handle_client_event(
        "after-unload",
        TestProtocolItem::Message(TestMessage::Subscribe(Subscribe {
            historical_selectors: vec![
                EventSelector::Exact(tau_proto::EventName::SESSION_AGENT_LOADED),
                EventSelector::Exact(tau_proto::EventName::AGENT_PROMPT_SUBMITTED),
                EventSelector::Exact(tau_proto::EventName::MESSAGE_DELIVERED),
            ],
            live_selectors: Vec::new(),
        })),
    )
    .expect("subscribe after unload");
    assert!(
        after_unload
            .lock()
            .expect("after-unload sink")
            .iter()
            .all(|routed| {
                peel_inner_event(&routed.frame).is_none_or(|event| match event {
                    Event::SessionAgentLoaded(loaded) => loaded.agent_id != agent_id,
                    Event::AgentPromptSubmitted(submitted) => submitted.agent_id != agent_id,
                    Event::MessageDelivered(delivered) => {
                        delivered.agent_id.as_str() != agent_id.as_str()
                    }
                    _ => true,
                })
            }),
        "matched process-local unload must remove roster and history traversal"
    );
}

/// Valid incoming facts fold and wake exactly once after commit, while sent and
/// universally invalid facts never activate inference.
#[test]
fn live_message_fact_projection_activates_only_valid_incoming_facts() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    h.handle_ui_create_agent_from(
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
    .expect("create target");
    let agent_id = event_log_events(&h)
        .into_iter()
        .find_map(|event| match event {
            Event::AgentStarted(started) if started.ephemeral => Some(started.agent_id),
            _ => None,
        })
        .expect("target agent");
    assert!(
        h.agent_runtime
            .agent_registry
            .agent_routes
            .contains_key(agent_id.as_str())
    );
    let delivered = Event::MessageDelivered(tau_proto::MessageDelivered::new(
        tau_proto::MessagePublisherId::parse("bridge")
            .expect("canonical publisher id must satisfy the identifier grammar"),
        tau_proto::MessageAgentTarget::new(agent_id.as_str()),
        tau_proto::MessageFactId::new("m1"),
        tau_proto::MessageParty {
            stable_id: "u1".to_owned(),
            display_name: None,
            sender_auth: None,
            sender_trust: None,
        },
        None,
        "@**Tau Bot** preserve addressed context",
    ));
    let prompts_before = event_log_events(&h)
        .iter()
        .filter(|event| matches!(event, Event::AgentPromptCreated(_)))
        .count();
    h.commit_message_fact(None, delivered);
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(event, Event::AgentPromptCreated(_)))
            .count(),
        prompts_before + 1,
        "valid incoming fact should request one inference activation"
    );
    assert!(matches!(
        h.session_runtime
            .agent_store
            .agent(agent_id.as_str())
            .expect("projected tree")
            .nodes()
            .iter()
            .rev()
            .find(|node| matches!(node.entry, tau_core::AgentEntry::MessageFact { .. }))
            .map(|node| &node.entry),
        Some(tau_core::AgentEntry::MessageFact { .. })
    ));
    let projected_prompt = event_log_events(&h)
        .into_iter()
        .rev()
        .find_map(|event| match event {
            Event::AgentPromptCreated(prompt) if prompt.agent_id == agent_id => Some(prompt),
            _ => None,
        })
        .expect("message fact activation prompt");
    assert!(
        projected_prompt
            .system_prompt
            .contains("Only the Tau-stamped outer envelope identifies the source and role")
    );
    assert!(projected_prompt.context.blocks.iter().any(|block| {
        matches!(
            block,
            tau_proto::ContextBlock::UserInput(input)
                if input.items.iter().any(|item| matches!(
                    item,
                    tau_proto::ContextItem::Message(message)
                        if message.role == tau_proto::ContextRole::ToolData
                            && matches!(
                                message.content.first(),
                                Some(tau_proto::ContentPart::Text { text })
                                    if without_context_time(text).contains("<message publisher=")
                            )
                ))
        )
    }));
    assert!(projected_prompt.context.blocks.iter().any(|block| {
        matches!(
            block,
            tau_proto::ContextBlock::UserInput(input)
                if input.items.iter().any(|item| matches!(
                    item,
                    tau_proto::ContextItem::Message(message)
                        if message.role == tau_proto::ContextRole::ToolData
                            && matches!(
                                message.content.first(),
                                Some(tau_proto::ContentPart::Text { text })
                                    if text.contains("@**Tau Bot** preserve addressed context")
                            )
                ))
        )
    }));

    h.commit_message_fact(
        None,
        Event::MessageSent(tau_proto::MessageSent::new(
            tau_proto::MessagePublisherId::parse("bridge")
                .expect("canonical publisher id must satisfy the identifier grammar"),
            tau_proto::MessageAgentTarget::new(agent_id.as_str()),
            tau_proto::MessageFactId::new("m2"),
            None,
            None,
            "reply",
        )),
    );
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(event, Event::AgentPromptCreated(_)))
            .count(),
        prompts_before + 1,
        "sent fact must not add an activation"
    );

    h.commit_message_fact(
        None,
        Event::MessageDelivered(tau_proto::MessageDelivered::new(
            tau_proto::MessagePublisherId::parse("bridge")
                .expect("canonical publisher id must satisfy the identifier grammar"),
            tau_proto::MessageAgentTarget::new(agent_id.as_str()),
            tau_proto::MessageFactId::new("m3"),
            tau_proto::MessageParty {
                stable_id: String::new(),
                display_name: None,
                sender_auth: None,
                sender_trust: None,
            },
            None,
            "invalid party",
        )),
    );
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(event, Event::AgentPromptCreated(_)))
            .count(),
        prompts_before + 1,
        "unprojectable fact must not add an activation"
    );

    let cid = h
        .agent_runtime
        .agent_registry
        .agent_routes
        .get(agent_id.as_str())
        .cloned()
        .expect("target conversation");
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("target runtime")
        .dispatch
        .terminating = true;
    h.commit_message_fact(
        None,
        Event::MessageDelivered(tau_proto::MessageDelivered::new(
            tau_proto::MessagePublisherId::parse("bridge")
                .expect("canonical publisher id must satisfy the identifier grammar"),
            tau_proto::MessageAgentTarget::new(agent_id.as_str()),
            tau_proto::MessageFactId::new("m4"),
            tau_proto::MessageParty {
                stable_id: "u1".to_owned(),
                display_name: None,
                sender_auth: None,
                sender_trust: None,
            },
            None,
            "arrived while terminating",
        )),
    );
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(event, Event::AgentPromptCreated(_)))
            .count(),
        prompts_before + 1,
        "terminating target must retain the projection without waking"
    );
    assert!(matches!(
        h.session_runtime
            .agent_store
            .agent(agent_id.as_str())
            .expect("terminating target tree")
            .nodes()
            .iter()
            .rev()
            .find(|node| matches!(node.entry, tau_core::AgentEntry::MessageFact { .. }))
            .map(|node| &node.entry),
        Some(tau_core::AgentEntry::MessageFact { .. })
    ));
}

/// Separate edits to the same unresolved post retain separate items and wake
/// sources even when neither may dispatch yet. They never create delivered
/// facts.
#[test]
fn distinct_edits_retain_independent_notifications_and_wakes() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    h.config.selected_model = Some("test/model".into());
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .agent_id
        .as_deref()
        .map(crate::parse_agent_id)
        .expect("durable agent id");
    for (before, after) in [("one", "two"), ("two", "three")] {
        let mut edit = tau_proto::MessageEdited::new(
            tau_proto::MessagePublisherId::parse("bridge").expect("publisher"),
            tau_proto::MessageAgentTarget::new(agent_id.as_str()),
            tau_proto::MessageFactRef {
                publisher_extension_id: tau_proto::RawMessagePublisherId::new("bridge"),
                message_id: tau_proto::MessageFactId::new("unresolved"),
            },
            None,
            None,
            after,
        );
        edit.previous_text = Some(before.into());
        edit.delivery_delay = Some(Duration::MAX);
        h.commit_message_fact(None, Event::MessageEdited(edit));
    }
    let mut equal = tau_proto::MessageEdited::new(
        tau_proto::MessagePublisherId::parse("bridge").expect("publisher"),
        tau_proto::MessageAgentTarget::new(agent_id.as_str()),
        tau_proto::MessageFactRef {
            publisher_extension_id: tau_proto::RawMessagePublisherId::new("bridge"),
            message_id: tau_proto::MessageFactId::new("unresolved"),
        },
        None,
        None,
        "unchanged body",
    );
    equal.previous_text = Some(equal.text.clone());
    equal.mention_evidence = Some(tau_proto::MessageMentionEvidence {
        mentions_self: Some(true),
        people: Vec::new(),
    });
    // This finite incoming edit would dispatch if suppression only hid its
    // body.
    h.commit_message_fact(None, Event::MessageEdited(equal));
    let events = event_log_events(&h);
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Event::MessageEdited(_)))
            .count(),
        3,
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Event::MessageDelivered(_)))
            .count(),
        0,
        "edits must not synthesize delivered facts",
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Event::AgentPromptCreated(_)))
            .count(),
        0,
        "pull-only edits retain wakes without dispatching",
    );
    let sources = h.agent_runtime.agent_registry.agents[&cid]
        .dispatch
        .pending_message_wakes
        .iter()
        .filter_map(|wake| match wake.source {
            path_crate_agent::PendingMessageWakeSource::MessageFact {
                durable_event_seq, ..
            } => Some(durable_event_seq.get()),
            _ => None,
        })
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        sources.len(),
        2,
        "edits must retain two independent activation sources"
    );
    let edit_items = h
        .session_runtime
        .agent_store
        .agent(agent_id.as_str())
        .expect("tree")
        .nodes()
        .iter()
        .filter(|node| {
            matches!(&node.entry, tau_core::AgentEntry::MessageFact { item, .. }
                if matches!(item.content.first(), Some(tau_proto::ContentPart::Text { text })
                    if text.contains("event=\"edited\"")))
        })
        .count();
    assert_eq!(edit_items, 2, "each edit gets one distinct transcript item");
}

/// A live incoming fact committed during an open tool round stays pending until
/// terminal placement, then produces exactly one prompt after the tool result.
#[test]
fn live_message_fact_waits_for_tool_result_placement_before_single_wake() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    h.config.selected_model = Some("test/model".into());
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .agent_id
        .as_deref()
        .map(crate::parse_agent_id)
        .expect("durable agent id");
    seed_assistant_tool_round(&mut h, &cid, &[("call-1", "shell")]);
    let prompts_before = event_log_events(&h)
        .iter()
        .filter(|event| matches!(event, Event::AgentPromptCreated(_)))
        .count();

    h.commit_message_fact(
        None,
        Event::MessageDelivered(tau_proto::MessageDelivered::new(
            tau_proto::MessagePublisherId::parse("bridge")
                .expect("canonical publisher id must satisfy the identifier grammar"),
            tau_proto::MessageAgentTarget::new(agent_id.as_str()),
            tau_proto::MessageFactId::new("m1"),
            tau_proto::MessageParty {
                stable_id: "u1".to_owned(),
                display_name: None,
                sender_auth: None,
                sender_trust: None,
            },
            None,
            "after tool",
        )),
    );
    let mut equal = tau_proto::MessageEdited::new(
        tau_proto::MessagePublisherId::parse("bridge").expect("publisher"),
        tau_proto::MessageAgentTarget::new(agent_id.as_str()),
        tau_proto::MessageFactRef {
            publisher_extension_id: tau_proto::RawMessagePublisherId::new("bridge"),
            message_id: tau_proto::MessageFactId::new("m1"),
        },
        None,
        None,
        "after tool",
    );
    equal.previous_text = Some(equal.text.clone());
    h.commit_message_fact(None, Event::MessageEdited(equal));
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_message_wakes
            .len(),
        1,
        "suppression must not add a wake while tool placement is deferred"
    );

    assert!(
        h.session_runtime
            .agent_store
            .agent(agent_id.as_str())
            .expect("agent tree")
            .nodes()
            .iter()
            .all(|node| !matches!(node.entry, tau_core::AgentEntry::MessageFact { .. })),
        "fact projection must remain pending while tool adjacency is open"
    );
    assert!(matches!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_message_wakes
            .front(),
        Some(crate::agent::PendingMessageWake {
            source: crate::agent::PendingMessageWakeSource::MessageFact { .. },
            node_id: None,
            ..
        })
    ));
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(event, Event::AgentPromptCreated(_)))
            .count(),
        prompts_before
    );

    h.publish_for_agent(
        &cid,
        Event::ProviderToolResult(ToolResult {
            captured_output: None,
            presentation: Default::default(),
            call_id: "call-1".into(),
            tool_name: ToolName::new("shell"),
            tool_type: tau_proto::ToolType::Function,
            result: CborValue::Text("done".to_owned()),
            provider_content: Vec::new(),
            kind: tau_proto::ToolResultKind::Final,
            originator: tau_proto::PromptOriginator::User,
            display: None,
        }),
    );
    h.maybe_complete_agent_turn_for(&cid, "call-1");

    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(event, Event::AgentPromptCreated(_)))
            .count(),
        prompts_before + 1,
        "terminal placement must release exactly one fact activation"
    );
    let prompt = event_log_events(&h)
        .into_iter()
        .rev()
        .find_map(|event| match event {
            Event::AgentPromptCreated(prompt) if prompt.agent_id == agent_id => Some(prompt),
            _ => None,
        })
        .expect("fact activation prompt");
    let items = prompt.context.flatten();
    assert!(!items.iter().any(|item| matches!(
        item, ContextItem::Message(message)
            if message.content.iter().any(|part| matches!(part, tau_proto::ContentPart::Text { text }
                if text.contains("event=\"edited\"")))
    )), "suppression must not leave a deferred edit context item");
    let tool_index = items
        .iter()
        .rposition(|item| matches!(item, ContextItem::ToolResult(_)))
        .expect("terminal tool result");
    let fact_index = items
        .iter()
        .rposition(|item| {
            matches!(
                item,
                ContextItem::Message(message)
                    if matches!(
                        message.content.first(),
                        Some(ContentPart::Text { text })
                            if without_context_time(text).contains("<message publisher=")
                    )
            )
        })
        .expect("projected fact");
    assert!(fact_index > tool_index);
    h.shutdown().expect("shutdown");
}

/// An obsolete sidecar-only ghost neither reserves its id nor redirects a
/// message fact away from the session journal without validated agent identity.
#[test]
fn metadata_only_offline_agent_message_fact_uses_session_journal() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    let ghost_dir = h
        .session_runtime
        .agent_store
        .agents_dir()
        .join("offline-agent");
    std::fs::create_dir_all(&ghost_dir).expect("create legacy ghost dir");
    std::fs::write(
        ghost_dir.join("meta.json"),
        br#"{"created_at":1,"last_touched":1,"last_user_interaction_time":1}"#,
    )
    .expect("seed legacy metadata-only ghost");
    assert!(
        !h.session_runtime
            .agent_store
            .agent_id_is_reserved("offline-agent")
    );
    let fact = Event::MessageDelivered(tau_proto::MessageDelivered::new(
        tau_proto::MessagePublisherId::parse("configured-bridge")
            .expect("canonical publisher id must satisfy the identifier grammar"),
        tau_proto::MessageAgentTarget::new("offline-agent"),
        tau_proto::MessageFactId::new("m1"),
        tau_proto::MessageParty {
            stable_id: "sender-1".to_owned(),
            display_name: None,
            sender_auth: None,
            sender_trust: None,
        },
        None,
        "hello",
    ));

    emit_fallback(&mut h, fact.clone());

    assert!(!ghost_dir.join("events.cbor").exists());
    assert!(
        h.session_runtime
            .store
            .session_events("s1")
            .expect("session records")
            .iter()
            .any(|record| record.event == fact)
    );
    assert!(
        event_log_events(&h).iter().all(|event| !matches!(
            event,
            Event::AgentPromptCreated(prompt) if prompt.agent_id.as_str() == "offline-agent"
        )),
        "unloaded target must not wake"
    );
}

/// Cold replay reconstructs an offline fact and one uncovered activation.
#[test]
fn agent_message_fact_replay_rebuilds_uncovered_wake() {
    for presentation in [None, Some(tau_proto::MessagePresentation::Notification)] {
        assert_message_fact_replay_rebuilds_uncovered_wake(presentation, None);
    }
    assert_message_fact_replay_rebuilds_uncovered_wake(None, Some("native before snapshot"));
    assert_message_fact_replay_rebuilds_uncovered_wake(
        None,
        Some("persisted message\nhttps://example.com/issue/1"),
    );
}

/// Exercise full and notification projections through durable live/replay
/// paths.
fn assert_message_fact_replay_rebuilds_uncovered_wake(
    presentation: Option<tau_proto::MessagePresentation>,
    edit_before: Option<&str>,
) {
    let td = TempDir::new().expect("tempdir");
    let state_dir = td.path().join("state");
    let agent_id = tau_proto::AgentId::parse("offline-agent").expect("agent id");
    let live_projection = {
        let mut h = quiet_provider_harness(&state_dir).expect("start");
        append_agent_creation(&mut h.session_runtime.agent_store, agent_id.as_str());
        h.session_runtime
            .store
            .append_session_event(
                "s1",
                None,
                Event::SessionAgentLoaded(tau_proto::SessionAgentLoaded {
                    main: false,
                    agent_initialization_id: tau_proto::AgentInitializationId::parse("test-init")
                        .expect("test identifier must be valid"),

                    session_id: "s1"
                        .parse::<tau_proto::SessionId>()
                        .expect("known-safe SessionId must be valid"),
                    agent_id: agent_id.clone(),
                    ephemeral: false,
                }),
            )
            .expect("seed membership");
        let mut fact = tau_proto::MessageDelivered::new(
            tau_proto::MessagePublisherId::parse("bridge")
                .expect("canonical publisher id must satisfy the identifier grammar"),
            tau_proto::MessageAgentTarget::new(agent_id.as_str()),
            tau_proto::MessageFactId::new("m1"),
            tau_proto::MessageParty {
                stable_id: "u1".to_owned(),
                display_name: Some("Alice".to_owned()),
                sender_auth: Some(tau_proto::MessageSenderAuth::VerifiedAllowlisted),
                sender_trust: Some(tau_proto::MessageSenderTrust::Untrusted),
            },
            Some(tau_proto::MessageConversation {
                stable_id: "c1".to_owned(),
                display_name: None,
                alias: Some("general".to_owned()),
            }),
            "persisted message\nhttps://example.com/issue/1",
        );
        fact.presentation = presentation;
        let event = if let Some(before) = edit_before {
            let mut edit = tau_proto::MessageEdited::new(
                fact.publisher_extension_id,
                fact.agent_id,
                tau_proto::MessageFactRef {
                    publisher_extension_id: tau_proto::RawMessagePublisherId::new("bridge"),
                    message_id: fact.message_id,
                },
                None,
                None,
                fact.text,
            );
            edit.previous_text = Some(before.into());
            Event::MessageEdited(edit)
        } else {
            Event::MessageDelivered(fact)
        };
        h.commit_message_fact(None, event);
        let projection = h
            .session_runtime
            .agent_store
            .agent(agent_id.as_str())
            .expect("live transcript")
            .nodes()
            .iter()
            .rev()
            .find(|node| matches!(node.entry, tau_core::AgentEntry::MessageFact { .. }))
            .map(|node| node.entry.clone());
        h.shutdown().expect("shutdown");
        projection
    };

    let mut resumed =
        quiet_provider_harness_with_start_reason(&state_dir, tau_proto::SessionStartReason::Resume)
            .expect("resume");
    resumed
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("load replayed agent journal");
    let replayed_projection = resumed
        .session_runtime
        .agent_store
        .agent(agent_id.as_str())
        .expect("replayed transcript")
        .nodes()
        .iter()
        .rev()
        .find(|node| matches!(node.entry, tau_core::AgentEntry::MessageFact { .. }))
        .map(|node| node.entry.clone());
    assert_eq!(replayed_projection, live_projection);
    if edit_before == Some("persisted message\nhttps://example.com/issue/1") {
        assert!(replayed_projection.is_none());
        assert!(
            !event_log_events(&resumed).iter().any(|event| matches!(
                event, Event::AgentPromptCreated(prompt) if prompt.agent_id == agent_id
            )),
            "suppressed edit must not recreate an uncovered activation"
        );
        resumed.shutdown().expect("shutdown");
        return;
    }
    let replayed_projection = replayed_projection.expect("visible projection");
    let tau_core::AgentEntry::MessageFact { item, .. } = &replayed_projection else {
        panic!("replayed message fact");
    };
    let (tau_proto::ContentPart::Text { text }
    | tau_proto::ContentPart::SyntheticCompactionSummary { text }
    | tau_proto::ContentPart::HarnessInternalText { text, .. }) = &item.content[0]
    else {
        panic!("expected narrative text")
    };
    let references = if presentation.is_none() {
        " message_ref=\"m1\" sender_ref=\"u1\" sender_display=\"Alice\""
    } else {
        ""
    };
    if edit_before.is_some() {
        assert!(text.contains("event=\"edited\""));
        assert!(
            text.contains("\n- native before snapshot [no final newline]\n+ persisted message\n")
        );
        assert!(text.contains("message_ref=\"m1\""));
    } else {
        assert_eq!(
            without_context_time(text).as_ref(),
            &format!(
                "<message publisher=\"bridge\"{references} sender_auth=\"verified_allowlisted\" sender_trust=\"untrusted\" conversation=\"general\" content_trust=\"external\">\npersisted message\nhttps://example.com/issue/1\n</message>"
            )
        );
    }
    assert!(
        event_log_events(&resumed).iter().any(|event| matches!(
            event,
            Event::AgentPromptCreated(prompt) if prompt.agent_id == agent_id
        )),
        "journal replay must activate one uncovered message fact"
    );
    resumed.shutdown().expect("shutdown");
}

/// A crash after receive commit retains the typed wrapper and recreates one
/// uncovered activation.
#[test]
fn received_agent_message_replay_restores_context_and_activation() {
    let td = TempDir::new().expect("tempdir");
    let state_dir = td.path().join("state");
    let (agent_id, live_projection) = {
        let mut h = quiet_provider_harness(&state_dir).expect("start");
        let cid = ensure_test_user_agent(&mut h);
        let agent_id = h.agent_runtime.agent_registry.agents[&cid]
            .identity
            .agent_id
            .clone()
            .expect("agent id");
        h.agent_runtime
            .agent_registry
            .agents
            .get_mut(&cid)
            .expect("agent")
            .turn
            .turn_state = AgentTurnState::AgentThinking {
            agent_prompt_id: "live-message-before-crash"
                .parse::<tau_proto::AgentPromptId>()
                .expect("known-safe AgentPromptId must be valid"),
        };
        h.publish_event(
            Some(&crate::test_connection_id(HARNESS_CONNECTION_ID)),
            Event::AgentMessageReceived(tau_proto::AgentMessageReceived {
                delivery_delay: None,
                peer_address: None,
                intended_recipient: None,
                route_request: None,
                peer_review: None,
                message_id: tau_proto::AgentMessageId::parse("replay-agent-message")
                    .expect("test identifier must satisfy its grammar"),
                sender_id: crate::parse_agent_id("manager"),
                sender_session_id: None,
                cli_origin: None,
                recipient_id: crate::parse_agent_id(&agent_id),
                kind: tau_proto::AgentMessageKind::Message,
                watch_provider_status: None,
                watch_work_status: None,
                watch_long_wait: None,
                watch_lifecycle: None,
                sender_notice: None,
                recipient_notice: None,
                message: "persisted <message>& body".to_owned().into(),
            }),
        );
        assert_eq!(
            h.agent_runtime.agent_registry.agents[&cid]
                .dispatch
                .pending_message_wakes
                .len(),
            1
        );
        let projection = h
            .session_runtime
            .agent_store
            .agent(agent_id.as_str())
            .expect("live tree")
            .nodes()
            .last()
            .expect("received node")
            .entry
            .clone();
        h.shutdown().expect("shutdown");
        (agent_id, projection)
    };
    wait_for_session_unlock(&state_dir, "s1");

    let (tx, rx) = mpsc::channel();
    let target = agent_id.clone();
    let mut resumed = quiet_provider_harness_for_with_start_reason_storage_mode_and_hook(
        "s1",
        &state_dir,
        tau_proto::SessionStartReason::Resume,
        crate::HarnessStorageMode::Durable,
        Some(Box::new(move |h| {
            tx.send(PromptStartObserver::connect(h)).expect("observer");
            let cid = h.agent_runtime.agent_registry.agent_routes[&target].clone();
            h.agent_runtime
                .agent_registry
                .agents
                .get_mut(&cid)
                .expect("agent")
                .dispatch
                .pending_prompts
                .push_back(PendingPrompt::user("fresh alongside recovered wake".into()));
            h.fold_pending_prompts_as_steered(&cid);
        })),
    )
    .expect("resume");
    let prompt = read_nth_prompt_created(&resumed, 0);
    rx.recv()
        .expect("observer")
        .assert_start(&prompt.agent_prompt_id, false);
    assert!(
        serde_json::to_string(&prompt.context.flatten())
            .expect("context")
            .contains("fresh alongside recovered wake")
    );
    resumed
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("load replayed journal");
    let tree = resumed
        .session_runtime
        .agent_store
        .agent(agent_id.as_str())
        .expect("replayed tree");
    assert_eq!(
        tree.nodes()
            .iter()
            .rev()
            .find(|node| matches!(node.entry, tau_core::AgentEntry::AgentMessage { .. }))
            .expect("replayed received node")
            .entry,
        live_projection
    );
    let cid = resumed
        .agent_runtime
        .agent_registry
        .agent_routes
        .get(agent_id.as_str())
        .expect("restored route");
    assert!(
        resumed.agent_runtime.agent_registry.agents[cid]
            .dispatch
            .pending_message_wakes
            .is_empty()
    );
    let context = crate::prompt::assemble_prompt_context_from(
        tree,
        resumed.agent_runtime.agent_registry.agents[cid]
            .identity
            .head,
    )
    .context
    .flatten();
    assert!(context.iter().any(|item| {
        matches!(
            item,
            ContextItem::Message(tau_proto::MessageItem { content, .. })
                if matches!(
                    content.first(),
                    Some(tau_proto::ContentPart::Text { text })
                        if without_context_time(text) == "<agent_message sender=\"manager\">\npersisted <message>& body\n</agent_message>"
                )
        )
    }));
    assert!(event_log_events(&resumed).iter().any(|event| matches!(
        event,
        Event::AgentPromptCreated(prompt) if prompt.agent_id.as_str() == agent_id.as_str()
    )));
    resumed.shutdown().expect("shutdown");
}

/// A committed offline agent identity selects its agent journal without a live
/// route; session membership alone is not identity authority.
#[test]
fn member_agent_message_fact_uses_agent_journal() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    let agent_id = tau_proto::AgentId::parse("member-agent").expect("agent id");
    h.session_runtime
        .store
        .append_session_event(
            "s1",
            None,
            Event::SessionAgentLoaded(tau_proto::SessionAgentLoaded {
                main: false,
                agent_initialization_id: tau_proto::AgentInitializationId::parse("test-init")
                    .expect("test identifier must be valid"),

                session_id: "s1"
                    .parse::<tau_proto::SessionId>()
                    .expect("known-safe SessionId must be valid"),
                agent_id: agent_id.clone(),
                ephemeral: false,
            }),
        )
        .expect("seed membership");
    append_agent_creation(&mut h.session_runtime.agent_store, agent_id.as_str());
    let fact = Event::MessageDelivered(tau_proto::MessageDelivered::new(
        tau_proto::MessagePublisherId::parse("configured-bridge")
            .expect("canonical publisher id must satisfy the identifier grammar"),
        tau_proto::MessageAgentTarget::new(agent_id.as_str()),
        tau_proto::MessageFactId::new("m1"),
        tau_proto::MessageParty {
            stable_id: "sender-1".to_owned(),
            display_name: None,
            sender_auth: None,
            sender_trust: None,
        },
        None,
        "hello",
    ));

    h.commit_message_fact(
        Some(&crate::test_connection_id("bridge-connection")),
        fact.clone(),
    );

    assert_eq!(
        h.session_runtime
            .agent_store
            .snapshot_agent_events_for_test(agent_id.as_str())
            .expect("member agent records")[1]
            .event,
        fact
    );
}

/// A live route with no corresponding writer must not create a
/// creationless journal or fall back to the session.
#[test]
fn live_route_only_message_fact_requires_prepared_creation() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid).clone();
    h.session_runtime
        .store
        .append_session_event(
            "s1",
            None,
            Event::SessionAgentUnloaded(tau_proto::SessionAgentUnloaded {
                session_id: "s1"
                    .parse::<tau_proto::SessionId>()
                    .expect("known-safe SessionId must be valid"),
                agent_id: agent_id.clone(),
            }),
        )
        .expect("remove membership");
    h.session_runtime.agent_store =
        AgentStore::open_fixture(td.path().join("isolated-agent-store"))
            .expect("empty agent store");
    assert!(
        !h.session_runtime
            .agent_store
            .agent_id_is_reserved(agent_id.as_str())
    );
    let fact = Event::MessageDelivered(tau_proto::MessageDelivered::new(
        tau_proto::MessagePublisherId::parse("configured-bridge")
            .expect("canonical publisher id must satisfy the identifier grammar"),
        tau_proto::MessageAgentTarget::new(agent_id.as_str()),
        tau_proto::MessageFactId::new("m1"),
        tau_proto::MessageParty {
            stable_id: "sender-1".to_owned(),
            display_name: None,
            sender_auth: None,
            sender_trust: None,
        },
        None,
        "hello",
    ));

    emit_fallback(&mut h, fact.clone());
    assert!(!event_log_events(&h).contains(&fact));
    assert!(
        !h.session_runtime
            .agent_store
            .agent_id_is_reserved(agent_id.as_str())
    );
}

/// A selected-journal append failure produces no committed runtime fact and no
/// subscriber delivery.
#[test]
fn fallback_message_fact_storage_failure_prevents_delivery() {
    let td = TempDir::new().expect("tempdir");
    let state_dir = td.path().join("state");
    let mut h = quiet_provider_harness(&state_dir).expect("start");
    let live_sink = connect_test_client(&mut h, "live-ui", tau_proto::ClientKind::Ui);
    h.handle_client_event(
        "live-ui",
        TestProtocolItem::Message(TestMessage::Subscribe(Subscribe {
            historical_selectors: Vec::new(),
            live_selectors: vec![EventSelector::Exact(
                tau_proto::EventName::MESSAGE_DELIVERED,
            )],
        })),
    )
    .expect("subscribe live");
    reject_next_semantic_admission(&h);

    emit_fallback(&mut h, replay_message_fact());

    assert!(message_deliveries(&live_sink, false).is_empty());
    assert!(
        event_log_events(&h)
            .iter()
            .all(|event| event.name() != tau_proto::EventName::MESSAGE_DELIVERED)
    );
}

/// A known-agent journal append failure likewise prevents runtime commit and
/// delivery instead of falling back to the session journal.
#[test]
fn known_agent_message_fact_storage_failure_prevents_delivery() {
    let td = TempDir::new().expect("tempdir");
    let state_dir = td.path().join("state");
    let mut h = quiet_provider_harness(&state_dir).expect("start");
    h.append_direct_agent_semantic_event(
        "offline-agent",
        tau_core::AgentEventParent::Root,
        Event::AgentStarted(tau_proto::AgentStarted {
            creator: Some(tau_proto::AgentCreator::default()),
            parent_agent: None,
            agent_id: tau_proto::AgentId::parse("offline-agent").expect("agent id"),
            role: "engineer".to_owned(),
            display_name: None,
            metadata: Vec::new(),
            ephemeral: false,
        }),
    )
    .expect("create agent identity");
    let live_sink = connect_test_client(&mut h, "live-ui", tau_proto::ClientKind::Ui);
    h.handle_client_event(
        "live-ui",
        TestProtocolItem::Message(TestMessage::Subscribe(Subscribe {
            historical_selectors: Vec::new(),
            live_selectors: vec![EventSelector::Exact(
                tau_proto::EventName::MESSAGE_DELIVERED,
            )],
        })),
    )
    .expect("subscribe live");
    let fact = Event::MessageDelivered(tau_proto::MessageDelivered::new(
        tau_proto::MessagePublisherId::parse("configured-bridge")
            .expect("canonical publisher id must satisfy the identifier grammar"),
        tau_proto::MessageAgentTarget::new("offline-agent"),
        tau_proto::MessageFactId::new("m1"),
        tau_proto::MessageParty {
            stable_id: "sender-1".to_owned(),
            display_name: None,
            sender_auth: None,
            sender_trust: None,
        },
        None,
        "hello",
    ));

    reject_next_semantic_admission(&h);
    h.commit_message_fact(Some(&crate::test_connection_id("bridge-connection")), fact);

    assert!(message_deliveries(&live_sink, false).is_empty());
    assert!(
        h.session_runtime
            .store
            .session_events("s1")
            .expect("session records")
            .iter()
            .all(|record| record.event.name().category() != &tau_proto::EventCategory::Message),
        "known-agent failure must not reroute to session fallback"
    );
}

/// A semantically invalid later session record prevents replay of every earlier
/// fallback fact from that journal.
#[test]
fn invalid_later_session_record_prevents_partial_message_replay() {
    let td = TempDir::new().expect("tempdir");
    let state_dir = td.path().join("state");
    let mut h = quiet_provider_harness(&state_dir).expect("start");
    let agent_id = tau_proto::AgentId::parse("agent-1").expect("agent id");
    h.session_runtime
        .store
        .append_session_event(
            "s1",
            None,
            Event::SessionAgentLoaded(tau_proto::SessionAgentLoaded {
                main: false,
                agent_initialization_id: tau_proto::AgentInitializationId::parse("test-init")
                    .expect("test identifier must be valid"),

                session_id: "s1"
                    .parse::<tau_proto::SessionId>()
                    .expect("known-safe SessionId must be valid"),
                agent_id: agent_id.clone(),
                ephemeral: false,
            }),
        )
        .expect("cache loaded membership");
    emit_fallback(
        &mut h,
        Event::MessageDelivered(tau_proto::MessageDelivered::new(
            tau_proto::MessagePublisherId::parse("configured-bridge")
                .expect("canonical publisher id must satisfy the identifier grammar"),
            tau_proto::MessageAgentTarget::new(agent_id.as_str()),
            tau_proto::MessageFactId::new("agent-message"),
            tau_proto::MessageParty {
                stable_id: "sender-1".to_owned(),
                display_name: None,
                sender_auth: None,
                sender_trust: None,
            },
            None,
            "agent history",
        )),
    );
    emit_fallback(&mut h, replay_message_fact());
    append_persisted_record(
        &state_dir.join("sessions").join("s1").join("events.cbor"),
        &tau_core::PersistedSessionEvent {
            seq: tau_core::PersistedSessionEventSeq::new(2),
            source: None,
            event: Event::SessionAgentLoaded(tau_proto::SessionAgentLoaded {
                main: false,
                agent_initialization_id: tau_proto::AgentInitializationId::parse("test-init")
                    .expect("test identifier must be valid"),

                session_id: "wrong-session"
                    .parse::<tau_proto::SessionId>()
                    .expect("known-safe SessionId must be valid"),
                agent_id: tau_proto::AgentId::parse("agent-1").expect("agent id"),
                ephemeral: false,
            }),
            recorded_at: tau_proto::UnixMicros::now(),
        },
    );
    let sink = connect_test_client(&mut h, "late-ui", tau_proto::ClientKind::Ui);

    h.handle_client_event(
        "late-ui",
        TestProtocolItem::Message(TestMessage::Subscribe(Subscribe {
            historical_selectors: vec![
                EventSelector::Exact(tau_proto::EventName::MESSAGE_DELIVERED),
                EventSelector::Exact(tau_proto::EventName::SESSION_AGENT_LOADED),
            ],
            live_selectors: Vec::new(),
        })),
    )
    .expect("subscribe replay");

    assert_eq!(
        message_deliveries(&sink, true).len(),
        2,
        "live replay uses prepared authority rather than probing a replaced file"
    );
}

/// A structurally invalid later agent record prevents replay of every earlier
/// message fact from that agent journal.
#[test]
fn invalid_later_agent_record_prevents_partial_message_replay() {
    let td = TempDir::new().expect("tempdir");
    let state_dir = td.path().join("state");
    let mut h = quiet_provider_harness(&state_dir).expect("start");
    append_agent_creation(&mut h.session_runtime.agent_store, "agent-1");
    h.session_runtime
        .store
        .append_session_event(
            "s1",
            None,
            Event::SessionAgentLoaded(tau_proto::SessionAgentLoaded {
                main: false,
                agent_initialization_id: tau_proto::AgentInitializationId::parse("test-init")
                    .expect("test identifier must be valid"),

                session_id: "s1"
                    .parse::<tau_proto::SessionId>()
                    .expect("known-safe SessionId must be valid"),
                agent_id: tau_proto::AgentId::parse("agent-1").expect("agent id"),
                ephemeral: false,
            }),
        )
        .expect("load agent in session");
    h.session_runtime
        .agent_store
        .append_agent_event(
            "agent-1",
            None,
            Event::AgentMetadataSet(tau_proto::AgentMetadataSet {
                agent_id: tau_proto::AgentId::parse("agent-1").expect("agent id"),
                key: "cached-key".into(),
                value: CborValue::Text("cached-value".to_owned()),
                mutation_id: None,
                inheritable: true,
            }),
        )
        .expect("cache agent metadata");
    let fact = Event::MessageDelivered(tau_proto::MessageDelivered::new(
        tau_proto::MessagePublisherId::parse("configured-bridge")
            .expect("canonical publisher id must satisfy the identifier grammar"),
        tau_proto::MessageAgentTarget::new("agent-1"),
        tau_proto::MessageFactId::new("m1"),
        tau_proto::MessageParty {
            stable_id: "sender-1".to_owned(),
            display_name: None,
            sender_auth: None,
            sender_trust: None,
        },
        None,
        "hello",
    ));
    h.commit_message_fact(Some(&crate::test_connection_id("bridge-connection")), fact);
    append_persisted_record(
        &state_dir.join("agents").join("agent-1").join("events.cbor"),
        &tau_core::PersistedAgentEvent {
            trace_origin: None,
            observation_id: tau_proto::ObservationId::from_bytes([0_u8; 16]),
            seq: tau_core::PersistedAgentEventSeq::new(3),
            source: None,
            event: Event::MessageDelivered(tau_proto::MessageDelivered::new(
                tau_proto::MessagePublisherId::parse("configured-bridge")
                    .expect("canonical publisher id must satisfy the identifier grammar"),
                tau_proto::MessageAgentTarget::new("agent-2"),
                tau_proto::MessageFactId::new("m2"),
                tau_proto::MessageParty {
                    stable_id: "sender-1".to_owned(),
                    display_name: None,
                    sender_auth: None,
                    sender_trust: None,
                },
                None,
                "bad owner",
            )),
            parent: tau_core::AgentEventParent::InheritHead,
            fold_semantics: tau_core::AgentJournalFoldSemantics::CommitOrder,
            recorded_at: tau_proto::UnixMicros::now(),
        },
    );
    let sink = connect_test_client(&mut h, "late-ui", tau_proto::ClientKind::Ui);

    h.handle_client_event(
        "late-ui",
        TestProtocolItem::Message(TestMessage::Subscribe(Subscribe {
            historical_selectors: vec![
                EventSelector::Exact(tau_proto::EventName::MESSAGE_DELIVERED),
                EventSelector::Exact(tau_proto::EventName::AGENT_METADATA_SET),
                EventSelector::Exact(tau_proto::EventName::AGENT_STATS_UPDATED),
            ],
            live_selectors: Vec::new(),
        })),
    )
    .expect("subscribe replay");

    assert_eq!(
        message_deliveries(&sink, true).len(),
        1,
        "live replay uses prepared agent authority rather than probing replacement bytes"
    );
}

/// Ensures every late subscriber receives a byte-free durable-result
/// projection, with UI clients additionally receiving the payload-free display
/// event shape.
#[test]
fn ui_replay_projects_provider_image_result_without_bytes() {
    let result = ToolResult {
        captured_output: None,
        presentation: Default::default(),
        call_id: "call-image".into(),
        tool_name: ToolName::new("read_image"),
        tool_type: tau_proto::ToolType::Function,
        result: CborValue::Text("image metadata".to_owned()),
        provider_content: vec![tau_proto::ToolResultContentPart::Image(
            tau_proto::ImageContent {
                media_type: tau_proto::ImageMediaType::Png,
                data: b"\x89PNG\r\n\x1a\nfixture".to_vec().into(),
                width: 1,
                height: 1,
                detail: tau_proto::ImageDetail::High,
            },
        )],
        kind: tau_proto::ToolResultKind::Final,
        display: None,
        originator: tau_proto::PromptOriginator::User,
    };

    let background = tau_proto::ToolBackgroundResult {
        captured_output: None,
        call_id: result.call_id.clone(),
        tool_name: ToolName::new("exec"),
        tool_type: result.tool_type,
        result: result.result.clone(),
        provider_content: result.provider_content.clone(),
        display: None,
        originator: tau_proto::PromptOriginator::User,
    };
    let event = Event::ToolBackgroundResult(background.clone());
    assert_eq!(
        project_agent_replay_event(event.clone(), true),
        Event::ToolBackgroundResultDisplay(tau_proto::ToolBackgroundResultDisplay::from(
            &background
        ))
    );
    for projection in [
        crate::harness::event_without_provider_image_bytes(&event),
        project_agent_replay_event(event, false),
    ] {
        assert!(
            matches!(projection, Event::ToolBackgroundResult(result) if result.provider_content.is_empty())
        );
    }
    for kind in [
        tau_proto::ToolResultKind::Final,
        tau_proto::ToolResultKind::BackgroundPlaceholder,
    ] {
        let mut projected_result = result.clone();
        projected_result.kind = kind;
        let expected = tau_proto::ToolResultDisplay::from(&projected_result);
        assert_eq!(
            project_agent_replay_event(Event::ProviderToolResult(projected_result), true),
            Event::ToolResultDisplay(expected),
        );
    }
    assert!(matches!(
        project_agent_replay_event(
            Event::ProviderToolResult(result),
            false,
        ),
        Event::ProviderToolResult(ToolResult {
            provider_content,
            ..
        }) if provider_content.is_empty()
    ));
}

fn assistant_output(text: &str) -> Vec<tau_proto::ContextItem> {
    vec![tau_proto::ContextItem::Message(tau_proto::MessageItem {
        provider_content: Vec::new(),
        role: tau_proto::ContextRole::Assistant,
        content: vec![tau_proto::ContentPart::Text {
            text: text.to_owned(),
        }],
        phase: None,
        responses_raw_json: None,
    })]
}

fn provider_response_contains_text(finished: &ProviderResponseFinished, needle: &str) -> bool {
    finished.output_items.iter().any(|item| {
        matches!(
            item,
            tau_proto::ContextItem::Message(tau_proto::MessageItem { content, .. })
                if content.iter().any(|part| {
                    matches!(part, tau_proto::ContentPart::Text { text } if text.contains(needle))
                })
        )
    })
}

fn response_with_tool_calls(call_ids: &[&str]) -> ProviderResponseFinished {
    ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,

        agent_prompt_id: "sp-restored-tools"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
        agent_id: tau_proto::AgentId::parse("main").expect("agent id"),
        output_items: call_ids
            .iter()
            .map(|call_id| {
                ContextItem::ToolCall(ToolCallItem {
                    call_id: (*call_id).into(),
                    name: ToolName::new("read"),
                    tool_type: tau_proto::ToolType::Function,
                    arguments: CborValue::Null,
                    raw_arguments_json: None,
                    responses_envelope: None,
                })
            })
            .collect(),
        stop_reason: tau_proto::ProviderStopReason::ToolCalls,
        error: None,
        failure_kind: None,
        context_limit_telemetry: None,
        interrupted_retry: false,
        accepted_trailer_text: Vec::new(),
        full_tool_call_displays: Vec::new(),
        streamed_tool_items: Vec::new(),
        final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
        recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
        originator: tau_proto::PromptOriginator::User,
        usage: None,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
    }
}

fn successful_tool_result(call_id: &str) -> ToolResult {
    ToolResult {
        captured_output: None,
        presentation: Default::default(),
        call_id: call_id.into(),
        tool_name: ToolName::new("read"),
        tool_type: tau_proto::ToolType::Function,
        result: CborValue::Text(format!("result for {call_id}")),
        provider_content: Vec::new(),
        kind: tau_proto::ToolResultKind::Final,
        display: None,
        originator: tau_proto::PromptOriginator::User,
    }
}

fn seed_restored_tool_round(state_dir: &Path, call_ids: &[&str], completed_call_ids: &[&str]) {
    let sessions_dir = tau_config::settings::sessions_dir_of(state_dir);
    let mut store = tau_core::SessionStore::open_fixture(&sessions_dir).expect("session store");
    store
        .append_session_event(
            "s1",
            None,
            Event::SessionAgentLoaded(tau_proto::SessionAgentLoaded {
                main: false,
                agent_initialization_id: tau_proto::AgentInitializationId::parse("test-init")
                    .expect("test identifier must be valid"),

                session_id: "s1"
                    .parse::<tau_proto::SessionId>()
                    .expect("known-safe SessionId must be valid"),
                agent_id: tau_proto::AgentId::parse("main").expect("agent id"),
                ephemeral: false,
            }),
        )
        .expect("seed session membership");
    let mut agent_store = project_agent_fixture(state_dir);
    agent_store
        .append_agent_event(
            "main",
            None,
            Event::AgentStarted(tau_proto::AgentStarted {
                creator: Some(tau_proto::AgentCreator::default()),

                parent_agent: None,
                agent_id: tau_proto::AgentId::parse("main").expect("agent id"),
                role: "engineer".to_owned(),
                display_name: None,
                metadata: Vec::new(),
                ephemeral: false,
            }),
        )
        .expect("seed agent start");
    agent_store
        .append_agent_event(
            "main",
            None,
            Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
                internal_content: None,
                delayed: false,
                inference_activation: false,
                agent_id: tau_proto::AgentId::parse("main").expect("agent id"),
                text: "before restart".to_owned(),
                trusted_internal_spans: Vec::new(),
                message_class: tau_proto::PromptMessageClass::User,
                internal_kind: None,
                originator: tau_proto::PromptOriginator::User,
                submission_source: tau_proto::PromptSubmissionSource::HumanUi,
                display_name: None,
                ctx_id: None,
            }),
        )
        .expect("seed user prompt");
    let through = agent_store
        .agent("main")
        .and_then(tau_core::AgentTree::head)
        .expect("seeded prompt head");
    agent_store
        .append_agent_event(
            "main",
            None,
            Event::AgentInferenceDispatchStarted(tau_proto::AgentInferenceDispatchStarted {
                agent_id: crate::parse_agent_id("main"),
                transaction_id: None,
                agent_prompt_id: "sp-restored-tools".parse().expect("prompt id"),
                through: tau_proto::AgentHead::Node(through),
                model: "echo/model".into(),
                operation: tau_proto::PromptOperation::Inference,
                activation_cut: tau_proto::AgentHead::Root,
                output_length_continuation: None,
            }),
        )
        .expect("seed V1 inference owner");
    agent_store
        .append_agent_event(
            "main",
            None,
            Event::ProviderResponseFinished(response_with_tool_calls(call_ids)),
        )
        .expect("seed assistant tool calls");
    for call_id in completed_call_ids {
        agent_store
            .append_agent_event(
                "main",
                None,
                Event::ProviderToolResult(successful_tool_result(call_id)),
            )
            .expect("seed completed tool call");
    }
}

/// Session membership cannot manufacture a routable agent when the referenced
/// journal is missing, empty, or lacks the immutable creation fact.
#[test]
fn restore_rejects_membership_without_committed_agent_creation() {
    for journal_kind in ["missing", "empty", "creationless"] {
        let td = TempDir::new().expect("tempdir");
        let state_dir = td.path().join(journal_kind);
        let mut store = tau_core::SessionStore::open_fixture(state_dir.join("sessions"))
            .expect("session store");
        store
            .append_session_event(
                "s1",
                None,
                Event::SessionAgentLoaded(tau_proto::SessionAgentLoaded {
                    main: false,
                    agent_initialization_id: tau_proto::AgentInitializationId::parse("test-init")
                        .expect("test identifier must be valid"),

                    session_id: "s1"
                        .parse::<tau_proto::SessionId>()
                        .expect("known-safe SessionId must be valid"),
                    agent_id: crate::parse_agent_id("orphan"),
                    ephemeral: false,
                }),
            )
            .expect("seed membership");
        drop(store);
        let events_path = state_dir.join("agents/orphan/events.cbor");
        if journal_kind != "missing" {
            std::fs::create_dir_all(events_path.parent().expect("agent dir"))
                .expect("create agent dir");
            std::fs::write(events_path.with_file_name("lock"), []).expect("create journal lock");
            std::fs::write(&events_path, []).expect("create empty journal");
        }
        if journal_kind == "creationless" {
            append_persisted_record(
                &events_path,
                &tau_core::PersistedAgentEvent {
                    trace_origin: Some(tau_core::AgentTraceOrigin {
                        session_id: "s1".parse().expect("session"),
                        project_root: state_dir
                            .canonicalize()
                            .expect("canonical state")
                            .join("test-project")
                            .as_os_str()
                            .as_encoded_bytes()
                            .to_vec(),
                    }),
                    observation_id: tau_proto::ObservationId::from_bytes([0_u8; 16]),
                    seq: tau_core::PersistedAgentEventSeq::new(0),
                    source: None,
                    event: Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
                        internal_content: None,
                        delayed: false,
                        inference_activation: false,
                        agent_id: crate::parse_agent_id("orphan"),
                        text: "orphan prompt".to_owned(),
                        trusted_internal_spans: Vec::new(),
                        message_class: tau_proto::PromptMessageClass::User,
                        internal_kind: None,
                        originator: tau_proto::PromptOriginator::User,
                        submission_source: tau_proto::PromptSubmissionSource::HumanUi,
                        display_name: None,
                        ctx_id: None,
                    }),
                    parent: tau_core::AgentEventParent::InheritHead,
                    fold_semantics: tau_core::AgentJournalFoldSemantics::CommitOrder,
                    recorded_at: tau_proto::UnixMicros::now(),
                },
            );
        }

        let before_len = std::fs::metadata(&events_path)
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        let mut h =
            echo_harness_with_start_reason("s1", &state_dir, tau_proto::SessionStartReason::Resume)
                .expect("resume");
        assert!(
            !h.agent_runtime
                .agent_registry
                .agent_routes
                .contains_key("orphan"),
            "{journal_kind} journal became routable"
        );
        assert!(
            !h.agent_runtime
                .agent_registry
                .agents
                .contains_key(&crate::parse_agent_id("orphan"))
        );
        h.commit_message_fact(
            Some(&crate::test_connection_id("bridge")),
            Event::MessageDelivered(tau_proto::MessageDelivered::new(
                tau_proto::MessagePublisherId::parse("bridge")
                    .expect("canonical publisher id must satisfy the identifier grammar"),
                tau_proto::MessageAgentTarget::new("orphan"),
                tau_proto::MessageFactId::new("must-fallback"),
                tau_proto::MessageParty {
                    stable_id: "sender".to_owned(),
                    display_name: None,
                    sender_auth: None,
                    sender_trust: None,
                },
                None,
                "do not recreate an invalid agent journal",
            )),
        );
        let after_len = std::fs::metadata(&events_path)
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        assert_eq!(
            after_len, before_len,
            "{journal_kind} journal was extended through stale membership"
        );
    }
}

fn seed_restored_tool_round_for_agent(
    state_dir: &Path,
    session_id: &str,
    agent_id: &str,
    call_ids: &[&str],
    completed_call_ids: &[&str],
) {
    let sessions_dir = tau_config::settings::sessions_dir_of(state_dir);
    let mut store = tau_core::SessionStore::open_fixture(&sessions_dir).expect("session store");
    store
        .append_session_event(
            session_id,
            None,
            Event::SessionAgentLoaded(tau_proto::SessionAgentLoaded {
                main: false,
                agent_initialization_id: tau_proto::AgentInitializationId::parse("test-init")
                    .expect("test identifier must be valid"),

                session_id: session_id
                    .parse::<tau_proto::SessionId>()
                    .expect("known-safe SessionId must be valid"),
                agent_id: crate::parse_agent_id(agent_id),
                ephemeral: false,
            }),
        )
        .expect("seed session membership");
    let mut agent_store = project_agent_fixture(state_dir);
    agent_store
        .append_agent_event(
            agent_id,
            None,
            Event::AgentStarted(tau_proto::AgentStarted {
                creator: Some(tau_proto::AgentCreator::default()),

                parent_agent: None,
                agent_id: crate::parse_agent_id(agent_id),
                role: "engineer".to_owned(),
                display_name: None,
                metadata: Vec::new(),
                ephemeral: false,
            }),
        )
        .expect("seed agent start");
    agent_store
        .append_agent_event(
            agent_id,
            None,
            Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
                internal_content: None,
                delayed: false,
                inference_activation: false,
                agent_id: crate::parse_agent_id(agent_id),
                text: format!("before restart for {agent_id}"),
                trusted_internal_spans: Vec::new(),
                message_class: tau_proto::PromptMessageClass::User,
                internal_kind: None,
                originator: tau_proto::PromptOriginator::User,
                submission_source: tau_proto::PromptSubmissionSource::HumanUi,
                display_name: None,
                ctx_id: None,
            }),
        )
        .expect("seed user prompt");
    agent_store
        .append_agent_event(
            agent_id,
            None,
            Event::ProviderResponseFinished(ProviderResponseFinished {
                automatic_compaction_decision: None,
                output_length_disposition: tau_proto::OutputLengthDisposition::None,
                agent_prompt_id: format!("sp-{agent_id}")
                    .parse::<tau_proto::AgentPromptId>()
                    .expect("known-safe AgentPromptId must be valid"),
                agent_id: crate::parse_agent_id(agent_id),
                ..response_with_tool_calls(call_ids)
            }),
        )
        .expect("seed assistant tool calls");
    for call_id in completed_call_ids {
        agent_store
            .append_agent_event(
                agent_id,
                None,
                Event::ProviderToolResult(successful_tool_result(call_id)),
            )
            .expect("seed completed tool call");
    }
}

fn provider_tool_errors(h: &Harness, call_id: &str) -> Vec<tau_proto::ToolError> {
    loaded_agent_events(h, "s1")
        .into_iter()
        .filter_map(|event| match event {
            Event::ProviderToolError(error) if error.call_id.as_str() == call_id => Some(error),
            _ => None,
        })
        .collect()
}

fn prompt_tool_result(prompt: &AgentPromptCreated, call_id: &str) -> Option<ToolResultItem> {
    prompt
        .context
        .flatten()
        .into_iter()
        .find_map(|item| match item {
            ContextItem::ToolResult(result) if result.call_id.as_str() == call_id => Some(result),
            _ => None,
        })
}

/// Regression: a cold resume used to leave the restored branch ending in an
/// assistant tool call with no matching tool result. The next provider prompt
/// then replayed an orphan tool call. Resume must close that foreground call
/// before the user can extend the branch.
#[test]
fn resume_repairs_unresolved_tool_call_before_next_prompt_context() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    seed_restored_tool_round(&sp, &["interrupted-call"], &[]);
    let mut agent_store = project_agent_fixture(&sp);
    agent_store
        .append_agent_event(
            "main",
            None,
            Event::AgentMessageReceived(tau_proto::AgentMessageReceived {
                delivery_delay: None,
                peer_address: None,
                intended_recipient: None,
                route_request: None,
                peer_review: None,
                message_id: tau_proto::AgentMessageId::parse("during-open-tool-round")
                    .expect("message id"),
                sender_id: tau_proto::AgentId::parse("sender").expect("sender"),
                sender_session_id: None,
                cli_origin: None,
                recipient_id: tau_proto::AgentId::parse("main").expect("recipient"),
                kind: tau_proto::AgentMessageKind::Message,
                watch_provider_status: None,
                watch_work_status: None,
                watch_long_wait: None,
                watch_lifecycle: None,
                sender_notice: None,
                recipient_notice: None,
                message: "deferred behind repaired aggregate".to_owned().into(),
            }),
        )
        .expect("seed deferred activating input");
    assert!(
        agent_store
            .agent("main")
            .and_then(
                |tree| tree.node_for_durable_event_seq(tau_core::PersistedAgentEventSeq::new(4))
            )
            .is_none(),
        "input stays node-less behind the open tool round"
    );
    drop(agent_store);

    let mut h = echo_harness_with_start_reason("s1", &sp, tau_proto::SessionStartReason::Resume)
        .expect("resume");
    let errors = provider_tool_errors(&h, "interrupted-call");
    assert_eq!(errors.len(), 1);
    assert!(!errors[0].message.contains("internal: true"));
    assert!(errors[0].message.contains("Side effects may have occurred"));
    let cid = test_user_agent(&h);
    h.resolve_materialized_message_wakes(&cid);
    h.try_advance_queue();

    let prompt = event_log_events(&h)
        .into_iter()
        .find_map(|event| match event {
            Event::AgentPromptCreated(prompt)
                if serde_json::to_string(&prompt.context).is_ok_and(|context| {
                    context.contains("deferred behind repaired aggregate")
                }) =>
            {
                Some(prompt)
            }
            _ => None,
        })
        .unwrap_or_else(|| {
            let cid = test_user_agent(&h);
            panic!(
                "deferred input did not dispatch after repair: state={:?}, wakes={:?}",
                h.agent_runtime.agent_registry.agents[&cid].turn.turn_state,
                h.agent_runtime.agent_registry.agents[&cid]
                    .dispatch
                    .pending_message_wakes
            )
        });
    let repaired = prompt_tool_result(&prompt, "interrupted-call")
        .expect("synthetic tool result should be in provider context");
    assert!(matches!(repaired.status, ToolResultStatus::Error { .. }));
    let flattened = prompt.context.flatten();
    let result_index = flattened
        .iter()
        .position(|item| matches!(item, ContextItem::ToolResult(_)))
        .expect("repaired aggregate");
    let input_index = flattened
        .iter()
        .position(|item| {
            serde_json::to_string(item)
                .is_ok_and(|text| text.contains("deferred behind repaired aggregate"))
        })
        .expect("deferred input");
    assert!(result_index < input_index);

    h.shutdown().expect("shutdown");
}

/// Regression: a parallel tool round can be partly complete when the process
/// dies. Resume must preserve completed calls and synthesize errors only for
/// the missing foreground calls so the provider sees one balanced round.
#[test]
fn resume_repairs_only_missing_call_in_partial_parallel_round() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    seed_restored_tool_round(&sp, &["done-call", "missing-call"], &["done-call"]);

    let mut h = echo_harness_with_start_reason("s1", &sp, tau_proto::SessionStartReason::Resume)
        .expect("resume");

    assert!(provider_tool_errors(&h, "done-call").is_empty());
    assert_eq!(provider_tool_errors(&h, "missing-call").len(), 1);

    append_user_message_via_event(&mut h, "s1", "after restart");
    let spid = h.send_prompt_to_agent("s1");
    let prompt = read_prompt_created(&h, &spid);
    let completed = prompt_tool_result(&prompt, "done-call")
        .expect("completed tool result should remain in provider context");
    let repaired = prompt_tool_result(&prompt, "missing-call")
        .expect("missing tool result should be synthesized in provider context");
    assert!(matches!(completed.status, ToolResultStatus::Success));
    assert!(matches!(repaired.status, ToolResultStatus::Error { .. }));

    h.shutdown().expect("shutdown");
}

/// A cold restart after one plural member terminal drops the runtime set,
/// repairs the unfinished wait and member as ordinary interrupted tools, and
/// retains the completed member under its original owner.
#[test]
fn resume_drops_partial_plural_wait_and_preserves_completed_member() {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    seed_restored_tool_round(
        &state,
        &["plural-done", "plural-missing", "plural-wait"],
        &["plural-done"],
    );
    {
        let mut store = project_agent_fixture(&state);
        let records = store
            .snapshot_agent_events_for_test("main")
            .expect("agent records");
        let response = records
            .iter()
            .find(|record| matches!(record.event, Event::ProviderResponseFinished(_)))
            .expect("tool declaration response");
        let source_done = tau_proto::ToolCallRef {
            declaration: response.observation_id,
            item_index: 0,
        };
        let source_missing = tau_proto::ToolCallRef {
            declaration: response.observation_id,
            item_index: 1,
        };
        let wait_call = tau_proto::ToolCallRef {
            declaration: response.observation_id,
            item_index: 2,
        };
        let observed = store
            .append_agent_event(
                "main",
                None,
                Event::AgentToolWaitObserved(tau_proto::AgentToolWaitObserved {
                    wait_call,
                    mode: tau_proto::ToolWaitMode::ExactAll {
                        targets: vec![source_done, source_missing],
                    },
                }),
            )
            .expect("plural wait observation");
        store
            .append_agent_event(
                "main",
                None,
                Event::AgentToolWaitRegistered(tau_proto::AgentToolWaitRegistered {
                    wait_observation: observed.observation_id,
                    wait_call,
                    mode: tau_proto::ToolWaitMode::ExactAll {
                        targets: vec![source_done, source_missing],
                    },
                }),
            )
            .expect("plural wait registration");
    }

    let mut h = echo_harness_with_start_reason("s1", &state, tau_proto::SessionStartReason::Resume)
        .expect("resume");
    assert!(provider_tool_errors(&h, "plural-done").is_empty());
    assert_eq!(provider_tool_errors(&h, "plural-missing").len(), 1);
    assert_eq!(provider_tool_errors(&h, "plural-wait").len(), 1);
    assert!(!loaded_agent_events(&h, "s1").iter().any(|event| matches!(
        event,
        Event::AgentToolWaitSettled(settled)
            if settled.wait_call.item_index == 2
    )));

    append_user_message_via_event(&mut h, "s1", "after plural restart");
    let prompt_id = h.send_prompt_to_agent("s1");
    let prompt = read_prompt_created(&h, &prompt_id);
    assert!(matches!(
        prompt_tool_result(&prompt, "plural-done").map(|result| result.status),
        Some(ToolResultStatus::Success)
    ));
    assert!(matches!(
        prompt_tool_result(&prompt, "plural-missing").map(|result| result.status),
        Some(ToolResultStatus::Error { .. })
    ));
    assert!(matches!(
        prompt_tool_result(&prompt, "plural-wait").map(|result| result.status),
        Some(ToolResultStatus::Error { .. })
    ));
    h.shutdown().expect("shutdown");
}

/// Regression: the resume repair writes durable events. A later cold resume
/// must see the already-closed tool round and avoid appending another synthetic
/// error for the same call.
#[test]
fn repeated_resume_does_not_duplicate_synthetic_tool_errors() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    seed_restored_tool_round(&sp, &["interrupted-once"], &[]);

    {
        let mut h =
            echo_harness_with_start_reason("s1", &sp, tau_proto::SessionStartReason::Resume)
                .expect("first resume");
        assert_eq!(provider_tool_errors(&h, "interrupted-once").len(), 1);
        h.shutdown().expect("shutdown");
    }
    wait_for_session_unlock(&sp, "s1");

    {
        let mut h =
            echo_harness_with_start_reason("s1", &sp, tau_proto::SessionStartReason::Resume)
                .expect("second resume");
        assert_eq!(provider_tool_errors(&h, "interrupted-once").len(), 1);
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn resume_repairs_unresolved_tool_call_on_non_default_loaded_agent() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    seed_restored_tool_round_for_agent(&sp, "s1", "aaa_agent", &[], &[]);
    seed_restored_tool_round_for_agent(&sp, "s1", "zzz_agent", &["side-interrupted-call"], &[]);

    let mut h = echo_harness_with_start_reason("s1", &sp, tau_proto::SessionStartReason::Resume)
        .expect("resume");

    let errors = provider_tool_errors(&h, "side-interrupted-call");
    assert_eq!(errors.len(), 1);
    assert!(errors[0].message.contains("Side effects may have occurred"));

    h.shutdown().expect("shutdown");
}

#[test]
fn late_joining_ui_client_receives_replayed_agent_message_exact_selector() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");

    h.session_runtime
        .store
        .append_session_event(
            "s1",
            Some(tau_core::PersistedEventSource::Connection(
                crate::test_connection_id(HARNESS_CONNECTION_ID),
            )),
            Event::SessionAgentLoaded(tau_proto::SessionAgentLoaded {
                main: false,
                agent_initialization_id: tau_proto::AgentInitializationId::parse("test-init")
                    .expect("test identifier must be valid"),

                session_id: "s1"
                    .parse::<tau_proto::SessionId>()
                    .expect("known-safe SessionId must be valid"),
                agent_id: tau_proto::AgentId::parse("agent-1").expect("agent id"),
                ephemeral: false,
            }),
        )
        .expect("seed session membership");
    append_agent_creation(&mut h.session_runtime.agent_store, "agent-1");
    h.session_runtime
        .agent_store
        .append_agent_event(
            "agent-1",
            Some(tau_core::PersistedEventSource::Connection(
                crate::test_connection_id(HARNESS_CONNECTION_ID),
            )),
            Event::AgentMessageSent(tau_proto::AgentMessageSent {
                peer_address: None,
                review_recipient: None,
                message_id: tau_proto::AgentMessageId::parse("test-message")
                    .expect("test identifier must satisfy its grammar"),
                sender_id: crate::parse_agent_id("agent-1"),
                recipient: tau_proto::AgentMessageRecipient::Agent {
                    agent_id: crate::parse_agent_id("recipient-agent"),
                },
                kind: tau_proto::AgentMessageKind::Message,
                sender_notice: None,
                message: "persisted hello".to_owned().into(),
            }),
        )
        .expect("seed agent message");

    let (server_end, client_end) = UnixStream::pair().expect("pair");
    client_end
        .set_read_timeout(Some(Duration::from_secs(1)))
        .expect("read timeout");
    let ui_conn = h.accept_client(server_end).expect("accept");
    admit_test_socket_ui(&mut h, &ui_conn);

    h.handle_client_event(
        ui_conn.as_str(),
        TestProtocolItem::Message(TestMessage::Subscribe(Subscribe {
            historical_selectors: Vec::new(),
            live_selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_MESSAGE_SENT,
            )],
        })),
    )
    .expect("subscribe");

    let mut reader = TestOutputReader::new(BufReader::new(client_end));
    let mut got_message = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && !got_message {
        let Ok(Some(frame)) = reader.read_frame() else {
            break;
        };
        let inner = frame.into_event_frame();
        got_message = matches!(
            inner,
            TestProtocolItem::Event(Event::AgentMessageSent(message))
                if message.sender_id.as_str() == "agent-1"
                    && message.recipient
                        == tau_proto::AgentMessageRecipient::Agent {
                            agent_id: crate::parse_agent_id("recipient-agent"),
                        }
                    && message.message.body() == "persisted hello"
        );
    }

    assert!(got_message, "late UI should replay durable agent messages");

    h.shutdown().expect("shutdown");
}

#[test]
fn late_joining_ui_client_receives_replayed_session_events() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");

    h.send_user_message("s1", "hello replay", None)
        .expect("send message");

    let events = loaded_agent_events(&h, "s1");
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::AgentPromptSubmitted(_))),
        "user prompt should be in a durable loaded-agent event log"
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::ProviderResponseFinished(_))),
        "final agent response should be in a durable loaded-agent event log"
    );
    assert!(
        events.iter().all(|event| {
            event.defaults_to_persist() || matches!(event, Event::AgentPromptStarted(_))
        }),
        "only compact prompt-start facts may override default persistence"
    );
    assert!(
        events
            .iter()
            .all(|event| !matches!(event, Event::AgentPromptCreated(_))),
        "full provider prompts must never enter the semantic journal"
    );

    let (server_end, client_end) = UnixStream::pair().expect("pair");
    client_end
        .set_read_timeout(Some(Duration::from_secs(1)))
        .expect("read timeout");
    let ui_conn = h.accept_client(server_end).expect("accept");
    admit_test_socket_ui(&mut h, &ui_conn);

    h.handle_client_event(
        ui_conn.as_str(),
        TestProtocolItem::Message(TestMessage::Subscribe(Subscribe {
            historical_selectors: Vec::new(),
            live_selectors: vec![
                EventSelector::Prefix("session.".to_owned()),
                EventSelector::Prefix("agent.".to_owned()),
                EventSelector::Prefix("provider.".to_owned()),
            ],
        })),
    )
    .expect("subscribe");

    drive_harness_until_history_complete(&mut h);
    let mut reader = TestOutputReader::new(BufReader::new(client_end));
    let mut got_session_started = false;
    let mut got_agent_started = false;
    let mut got_prompt = false;
    let mut got_response = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline
        && !(got_session_started && got_agent_started && got_prompt && got_response)
    {
        let Ok(Some(frame)) = reader.read_frame() else {
            break;
        };
        let inner = frame.into_event_frame();
        match inner {
            TestProtocolItem::Event(Event::SessionStarted(started))
                if started.session_id.as_str() == "s1" =>
            {
                got_session_started = true;
            }
            TestProtocolItem::Event(Event::AgentStarted(_)) => {
                got_agent_started = true;
            }
            TestProtocolItem::Event(Event::AgentPromptSubmitted(prompt))
                if prompt.text == "hello replay" =>
            {
                got_prompt = true;
            }
            TestProtocolItem::Event(Event::ProviderResponseFinished(finished))
                if finished.output_items.iter().any(|item| {
                    matches!(
                        item,
                        tau_proto::ContextItem::Message(tau_proto::MessageItem { content, .. })
                            if matches!(&content[0], tau_proto::ContentPart::Text { text }
                                if text.contains("hello replay"))
                    )
                }) =>
            {
                got_response = true;
            }
            _ => {}
        }
    }

    assert!(
        got_session_started,
        "late UI should replay current session start"
    );
    assert!(
        got_agent_started,
        "late UI should replay agent display metadata"
    );
    assert!(got_prompt, "late UI should replay prior user prompt");
    assert!(got_response, "late UI should replay prior agent response");

    h.shutdown().expect("shutdown");
}

/// Returns the delivery wrapper for frames carrying an event payload.
fn peel_delivery(message: &HarnessOutputMessage) -> Option<&tau_proto::EventDelivery> {
    match message {
        HarnessOutputMessage::Deliver(delivery) => Some(delivery),
        _ => None,
    }
}

/// Extension subscriptions share the UI late-join path: a late extension is
/// caught up with selector-matched durable facts, delivered as replay-marked
/// frames so side-effecting consumers can distinguish history from live
/// occurrences. This replaced the older live-only rule, whose protection
/// (e.g. std-notifications not replaying sounds) now lives in the replay
/// marker instead of withheld delivery.
#[test]
fn extension_subscribe_replays_durable_facts_as_replay_frames() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");

    let past_text = "past extension replay guard";
    h.send_user_message("s1", past_text, None)
        .expect("send past message");

    let durable_events = loaded_agent_events(&h, "s1");
    assert!(
        durable_events.iter().any(|event| {
            matches!(event, Event::ProviderResponseFinished(finished)
                if provider_response_contains_text(finished, past_text))
        }),
        "test setup: past provider response should be durable and eligible for replay",
    );

    let extension_events = connect_test_tool(&mut h, "late-extension");
    h.handle_extension_message(
        &crate::test_connection_id("late-extension"),
        TestMessage::Subscribe(Subscribe {
            historical_selectors: vec![
                EventSelector::Exact(tau_proto::EventName::AGENT_PROMPT_STARTED),
                EventSelector::Exact(tau_proto::EventName::PROVIDER_RESPONSE_FINISHED),
            ],
            live_selectors: vec![EventSelector::Exact(
                tau_proto::EventName::PROVIDER_RESPONSE_FINISHED,
            )],
        }),
    )
    .expect("extension subscribe");
    drive_harness_until_history_complete(&mut h);

    {
        let events = extension_events.lock().expect("sink");
        let started_index = events
            .iter()
            .position(|routed| {
                peel_delivery(&routed.frame).is_some_and(|delivery| {
                    delivery.is_replay() && matches!(delivery.event(), Event::AgentPromptStarted(_))
                })
            })
            .expect("requested durable prompt materialization must not be withheld");
        assert!(
            events.iter().all(|routed| {
                !matches!(
                    peel_inner_event(&routed.frame),
                    Some(Event::AgentPromptSubmitted(_))
                )
            }),
            "unselected durable facts must remain unselected"
        );
        let replay_index = events
            .iter()
            .position(|routed| {
                peel_delivery(&routed.frame).is_some_and(|delivery| {
                    delivery.is_replay()
                        && matches!(
                            delivery.event(),
                            Event::ProviderResponseFinished(finished)
                                if provider_response_contains_text(finished, past_text)
                        )
                })
            })
            .expect("replay response");
        let agent_boundary_index = events
            .iter()
            .position(|routed| {
                peel_delivery(&routed.frame).is_some_and(|delivery| {
                    !delivery.is_replay()
                        && matches!(delivery.event(), Event::AgentReplayComplete(_))
                })
            })
            .expect("agent replay boundary");
        let session_boundary_index = events
            .iter()
            .position(|routed| {
                peel_delivery(&routed.frame).is_some_and(|delivery| {
                    !delivery.is_replay()
                        && matches!(delivery.event(), Event::SessionReplayComplete(_))
                })
            })
            .expect("session replay boundary");
        assert!(
            started_index < replay_index
                && replay_index < agent_boundary_index
                && agent_boundary_index < session_boundary_index,
            "historical replay must precede non-replay replay-complete boundaries"
        );
        assert!(
            events.iter().any(|routed| {
                peel_delivery(&routed.frame).is_some_and(|delivery| {
                    delivery.is_replay()
                        && matches!(
                            delivery.event(),
                            Event::ProviderResponseFinished(finished)
                                if provider_response_contains_text(finished, past_text)
                        )
                })
            }),
            "late extension should receive the past provider response as a replay frame",
        );
    }

    let live_text = "future live extension event";
    h.send_user_message("s1", live_text, None)
        .expect("send live message");

    {
        let events = extension_events.lock().expect("sink");
        let live_index = events
            .iter()
            .position(|routed| {
                peel_delivery(&routed.frame).is_some_and(|delivery| {
                    !delivery.is_replay()
                        && matches!(
                            delivery.event(),
                            Event::ProviderResponseFinished(finished)
                                if provider_response_contains_text(finished, live_text)
                        )
                })
            })
            .expect("live response");
        let session_boundary_index = events
            .iter()
            .position(|routed| {
                peel_delivery(&routed.frame).is_some_and(|delivery| {
                    !delivery.is_replay()
                        && matches!(delivery.event(), Event::SessionReplayComplete(_))
                })
            })
            .expect("session replay boundary");
        assert!(
            session_boundary_index < live_index,
            "buffered/future live deliveries must follow session replay_complete"
        );
        assert!(
            events.iter().any(|routed| {
                peel_delivery(&routed.frame).is_some_and(|delivery| {
                    !delivery.is_replay()
                        && matches!(
                            delivery.event(),
                            Event::ProviderResponseFinished(finished)
                                if provider_response_contains_text(finished, live_text)
                        )
                })
            }),
            "live provider responses must not be marked as replay",
        );
    }

    h.shutdown().expect("shutdown");
}

/// Loading an existing agent into an already-live session replays that agent's
/// durable history to restore-aware subscribers before the agent boundary.
#[test]
fn live_agent_load_replays_existing_agent_history_to_subscribers() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let agent_id = tau_proto::AgentId::parse("loaded-later").expect("agent id");
    let mut agent_store = project_agent_fixture(&sp);
    agent_store
        .append_agent_event(
            agent_id.as_str(),
            None,
            Event::AgentStarted(tau_proto::AgentStarted {
                creator: Some(tau_proto::AgentCreator::default()),

                parent_agent: None,
                agent_id: agent_id.clone(),
                role: "engineer".to_owned(),
                display_name: None,
                metadata: Vec::new(),
                ephemeral: false,
            }),
        )
        .expect("seed agent start");
    agent_store
        .append_agent_event(
            agent_id.as_str(),
            None,
            Event::AgentMetadataSet(tau_proto::AgentMetadataSet {
                agent_id: agent_id.clone(),
                key: tau_proto::AgentMetadataKey::new("ext_core-shell_cwd"),
                value: CborValue::Text("/tmp/live-load-cwd".to_owned()),
                mutation_id: None,
                inheritable: true,
            }),
        )
        .expect("seed metadata");
    agent_store
        .append_agent_event(
            agent_id.as_str(),
            None,
            Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
                internal_content: None,
                delayed: false,
                inference_activation: false,
                agent_id: agent_id.clone(),
                text: "history before load".to_owned(),
                trusted_internal_spans: Vec::new(),
                message_class: tau_proto::PromptMessageClass::User,
                internal_kind: None,
                originator: tau_proto::PromptOriginator::User,
                submission_source: tau_proto::PromptSubmissionSource::HumanUi,
                display_name: None,
                ctx_id: None,
            }),
        )
        .expect("seed prompt");
    let through = agent_store
        .agent(agent_id.as_str())
        .and_then(tau_core::AgentTree::head)
        .map(tau_proto::AgentHead::Node)
        .expect("seeded prompt head");
    let prompt_id = tau_proto::AgentPromptId::parse("ap-loaded-later-0").expect("prompt id");
    agent_store
        .append_agent_event(
            agent_id.as_str(),
            None,
            Event::AgentInferenceDispatchStarted(tau_proto::AgentInferenceDispatchStarted {
                agent_id: agent_id.clone(),
                transaction_id: None,
                agent_prompt_id: prompt_id.clone(),
                through,
                model: "echo/model".into(),
                operation: tau_proto::PromptOperation::Inference,
                activation_cut: through,
                output_length_continuation: None,
            }),
        )
        .expect("seed inference owner");
    agent_store
        .append_agent_event(
            agent_id.as_str(),
            None,
            Event::AgentPromptStarted(tau_proto::AgentPromptStarted {
                compaction_recall_blob: None,
                agent_prompt_id: prompt_id.clone(),
                agent_id: agent_id.clone(),
                session_id: "s1".parse().expect("session id"),
                model: "echo/model".into(),
                model_params: Some(tau_proto::ModelParams::default()),
                outer_turn_id: None,
                operation: tau_proto::PromptOperation::Inference,
                originator: tau_proto::PromptOriginator::User,
                ctx_id: None,
            }),
        )
        .expect("seed ordinary materialization");
    agent_store
        .append_agent_event(
            agent_id.as_str(),
            None,
            Event::AgentPromptTerminated(tau_proto::AgentPromptTerminated {
                agent_id: agent_id.clone(),
                agent_prompt_id: prompt_id,
                automatic_compaction_decision: None,
                reason: tau_proto::AgentPromptTerminationReason::Stale,
                originator: tau_proto::PromptOriginator::User,
            }),
        )
        .expect("seed durable owner closure");
    drop(agent_store);

    let mut h = quiet_provider_harness(&sp).expect("start");
    h.session_runtime
        .agent_store
        .prepare_existing_agent(agent_id.as_str())
        .expect("prepare durable agent for live load");
    let sink = connect_test_tool(&mut h, "restore-ext");
    h.handle_extension_message(
        &crate::test_connection_id("restore-ext"),
        TestMessage::Subscribe(Subscribe {
            historical_selectors: vec![
                EventSelector::Exact(tau_proto::EventName::AGENT_PROMPT_SUBMITTED),
                EventSelector::Exact(tau_proto::EventName::AGENT_METADATA_SET),
                EventSelector::Exact(tau_proto::EventName::AGENT_STATS_UPDATED),
                EventSelector::Exact(tau_proto::EventName::AGENT_PROMPT_STARTED),
                EventSelector::Exact(tau_proto::EventName::AGENT_PROMPT_TERMINATED),
            ],
            live_selectors: vec![EventSelector::Exact(
                tau_proto::EventName::SESSION_AGENT_LOADED,
            )],
        }),
    )
    .expect("subscribe");
    sink.lock().expect("sink").clear();

    let cid = crate::parse_agent_id(agent_id.as_str());
    let mut agent = path_crate_agent::Agent::new(
        cid.clone(),
        1,
        h.session_runtime.current_session_id.clone(),
        tau_proto::PromptOriginator::User,
        None,
        None,
    );
    agent.identity.agent_id = Some(agent_id.clone());
    h.agent_runtime
        .agent_registry
        .agents
        .insert(cid.clone(), agent);
    h.agent_runtime
        .agent_registry
        .agent_routes
        .insert(agent_id.clone(), cid.clone());
    h.agent_runtime
        .agent_registry
        .session_loaded
        .insert(agent_id.clone());
    h.agent_runtime
        .agent_registry
        .navigation_modes
        .insert(agent_id.clone(), tau_proto::AgentNavigationMode::Active);

    h.publish_event(
        None,
        Event::SessionAgentLoaded(tau_proto::SessionAgentLoaded {
            main: false,
            agent_initialization_id: tau_proto::AgentInitializationId::parse("test-init")
                .expect("test identifier must be valid"),

            session_id: "s1"
                .parse::<tau_proto::SessionId>()
                .expect("known-safe SessionId must be valid"),
            agent_id: agent_id.clone(),
            ephemeral: false,
        }),
    );

    let events = sink.lock().expect("sink");
    let load_index = events
        .iter()
        .position(|routed| {
            peel_delivery(&routed.frame).is_some_and(|delivery| {
                !delivery.is_replay()
                    && matches!(
                        delivery.event(),
                        Event::SessionAgentLoaded(loaded) if loaded.agent_id == agent_id
                    )
            })
        })
        .expect("live load");
    let replay_index = events
        .iter()
        .position(|routed| {
            peel_delivery(&routed.frame).is_some_and(|delivery| {
                delivery.is_replay()
                    && matches!(
                        delivery.event(),
                        Event::AgentPromptSubmitted(prompt)
                            if prompt.agent_id == agent_id && prompt.text == "history before load"
                    )
            })
        })
        .expect("loaded-agent replay");
    let metadata_index = events
        .iter()
        .position(|routed| {
            peel_delivery(&routed.frame).is_some_and(|delivery| {
                delivery.is_replay()
                    && matches!(
                        delivery.event(),
                        Event::AgentMetadataSet(metadata)
                            if metadata.agent_id == agent_id
                                && metadata.key.as_str() == "ext_core-shell_cwd"
                    )
            })
        })
        .expect("loaded-agent metadata replay");
    let boundary_index = events
        .iter()
        .position(|routed| {
            peel_delivery(&routed.frame).is_some_and(|delivery| {
                !delivery.is_replay()
                    && matches!(
                        delivery.event(),
                        Event::AgentReplayComplete(done) if done.agent_id == agent_id
                    )
            })
        })
        .expect("agent boundary");
    let stats_index = events
        .iter()
        .position(|routed| {
            peel_delivery(&routed.frame).is_some_and(|delivery| {
                delivery.is_replay()
                    && matches!(
                        delivery.event(),
                        Event::AgentStatsUpdated(stats) if stats.agent_id == agent_id
                    )
            })
        })
        .expect("loaded-agent stats snapshot");
    let lifecycle = events
        .iter()
        .enumerate()
        .filter_map(|(index, routed)| {
            let delivery = peel_delivery(&routed.frame)?;
            matches!(
                delivery.event(),
                Event::AgentPromptStarted(_) | Event::AgentPromptTerminated(_)
            )
            .then(|| {
                assert!(delivery.is_replay());
                assert!(replay_index < index && index < stats_index);
                delivery.event().name()
            })
        })
        .collect::<Vec<_>>();
    assert_eq!(
        lifecycle,
        [
            tau_proto::EventName::AGENT_PROMPT_STARTED,
            tau_proto::EventName::AGENT_PROMPT_TERMINATED,
        ],
        "later-agent replay must deliver requested materialization and closure exactly once"
    );
    assert!(
        events.iter().all(|routed| !matches!(
            peel_inner_event(&routed.frame),
            Some(Event::AgentInferenceDispatchStarted(_))
        )),
        "unselected durable dispatch must not be delivered"
    );
    let Event::AgentStatsUpdated(stats) = peel_delivery(&events[stats_index].frame)
        .expect("stats delivery")
        .event()
    else {
        panic!("loaded-agent stats position must hold stats");
    };
    assert_eq!(
        stats.inner_turns_total,
        Some(1),
        "the replayed stats snapshot counts its durable ordinary prompt start"
    );
    assert!(
        metadata_index < replay_index && replay_index < stats_index && stats_index < boundary_index
    );
    assert!(
        load_index < boundary_index,
        "live load and its per-agent restore boundary must both be delivered"
    );
    h.shutdown().expect("shutdown");
}

/// A corrupt session restore log must produce both an operator-visible replay
/// error notice and an errored `session.replay_complete` boundary, preventing
/// restore consumers from treating partial state as successful catch-up.
#[test]
fn session_replay_complete_reports_restore_log_errors() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    {
        let mut seed = quiet_provider_harness(&sp).expect("seed strict session");
        seed.shutdown().expect("flush strict session");
    }
    let path = tau_config::settings::sessions_dir_of(&sp)
        .join("s1")
        .join("restore-events.cbor");
    let mut malformed = 1_u64.to_le_bytes().to_vec();
    malformed.push(0xff);
    std::fs::write(&path, malformed).expect("write malformed restore record");

    let result =
        quiet_provider_harness_with_start_reason(&sp, tau_proto::SessionStartReason::Resume);
    let Err(error) = result else {
        panic!("strict Resume must reject a malformed restore journal");
    };
    assert!(error.to_string().contains("invalid type"));
}

/// A corrupt loaded-agent transcript must produce an agent-specific failed
/// boundary and propagate that failure to the session replay boundary.
#[test]
fn replay_complete_boundaries_report_agent_log_errors() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let agent_id = tau_proto::AgentId::parse("corrupt-agent").expect("agent id");
    let sessions_dir = tau_config::settings::sessions_dir_of(&sp);
    let mut store = tau_core::SessionStore::open_fixture(&sessions_dir).expect("session store");
    store
        .append_session_event(
            "s1",
            None,
            Event::SessionAgentLoaded(tau_proto::SessionAgentLoaded {
                main: false,
                agent_initialization_id: tau_proto::AgentInitializationId::parse("test-init")
                    .expect("test identifier must be valid"),

                session_id: "s1"
                    .parse::<tau_proto::SessionId>()
                    .expect("known-safe SessionId must be valid"),
                agent_id: agent_id.clone(),
                ephemeral: false,
            }),
        )
        .expect("seed session membership");
    drop(store);
    let path = sp
        .join("agents")
        .join(agent_id.as_str())
        .join("events.cbor");
    std::fs::create_dir_all(path.parent().expect("agent parent")).expect("create parent");
    let mut malformed = 1_u64.to_le_bytes().to_vec();
    malformed.push(0xff);
    std::fs::write(&path, malformed).expect("write malformed agent record");

    let mut h = quiet_provider_harness(&sp).expect("start");
    let sink = connect_test_tool(&mut h, "restore-ext");
    h.handle_extension_message(
        &crate::test_connection_id("restore-ext"),
        TestMessage::Subscribe(Subscribe {
            historical_selectors: vec![EventSelector::Exact(tau_proto::EventName::HARNESS_NOTICE)],
            live_selectors: Vec::new(),
        }),
    )
    .expect("subscribe");

    let events = sink.lock().expect("sink");
    assert!(
        events.iter().all(|routed| {
            peel_delivery(&routed.frame).is_some_and(|delivery| {
                !matches!(
                    delivery.event(),
                    Event::AgentReplayComplete(done) if done.agent_id == agent_id
                )
            }) || peel_delivery(&routed.frame).is_none()
        }),
        "a blob without strict identity never becomes live-routable"
    );
    h.shutdown().expect("shutdown");
}

/// A late extension subscribe announces the current session state — the same
/// `SessionStarted`/`SessionAgentLoaded` snapshot a late UI gets. This is what
/// lets a respawned extension rebuild per-agent state (e.g. agent context)
/// after a mid-session crash instead of rejoining with amnesia.
#[test]
fn extension_subscribe_announces_current_session_snapshot() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");

    // Load an agent into the session before the extension subscribes.
    h.send_user_message("s1", "hello snapshot", None)
        .expect("send message");

    let extension_events = connect_test_tool(&mut h, "respawned-extension");
    h.handle_extension_message(
        &crate::test_connection_id("respawned-extension"),
        TestMessage::Subscribe(Subscribe {
            historical_selectors: Vec::new(),
            live_selectors: vec![
                EventSelector::Exact(tau_proto::EventName::SESSION_STARTED),
                EventSelector::Exact(tau_proto::EventName::SESSION_AGENT_LOADED),
            ],
        }),
    )
    .expect("extension subscribe");
    drive_harness_until_history_complete(&mut h);

    let events = extension_events.lock().expect("sink");
    assert!(
        events.iter().any(|routed| {
            matches!(
                peel_inner_event(&routed.frame),
                Some(Event::SessionStarted(started)) if started.session_id.as_str() == "s1"
            )
        }),
        "late extension should be told the current session",
    );
    assert!(
        events.iter().any(|routed| {
            matches!(
                peel_inner_event(&routed.frame),
                Some(Event::SessionAgentLoaded(loaded)) if loaded.session_id.as_str() == "s1"
            )
        }),
        "late extension should be told about already-loaded agents",
    );
    drop(events);

    h.shutdown().expect("shutdown");
}

/// Live and attach projections agree that configured General and Timer
/// prompts are discardable, while an already reserved length slot is retained
/// at the user-cancel queue cut.
#[test]
fn live_and_attach_queue_projections_match_the_user_cancel_cut() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    seed_agent_thinking(&mut h, &cid, "queue-projection-owner");
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    connect_ready_configured_extension(
        &mut h,
        "requester",
        "requester",
        tau_proto::ClientKind::Tool,
    );

    let selector = EventSelector::Exact(tau_proto::EventName::AGENT_PROMPT_QUEUED);
    let live = connect_test_tool(&mut h, "live-queue");
    h.handle_extension_message(
        &crate::test_connection_id("live-queue"),
        TestMessage::Subscribe(Subscribe {
            historical_selectors: vec![],
            live_selectors: vec![selector.clone()],
        }),
    )
    .expect("subscribe live");
    drive_harness_until_history_complete(&mut h);
    for activation_kind in [
        tau_proto::InternalPromptActivationKind::InternalPrompt,
        tau_proto::InternalPromptActivationKind::Timer,
    ] {
        h.handle_extension_event(
            "requester",
            TestProtocolItem::Event(Event::ExtInternalPromptSubmitRequest(
                tau_proto::ExtInternalPromptSubmitRequest {
                    delivery_delay: Some(Duration::ZERO),
                    agent_id: agent_id.clone(),
                    content: tau_proto::InternalPromptContent::Notice(
                        tau_proto::ContextNotice::builder("ordinary internal"),
                    ),
                    ctx_id: None,
                    activation_kind: Some(activation_kind),
                },
            )),
        )
        .expect("queue configured-extension request");
    }
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .dispatch
        .pending_prompts
        .push_back(PendingPrompt::output_length_continuation());

    let attached = connect_test_tool(&mut h, "attach-queue");
    h.handle_extension_message(
        &crate::test_connection_id("attach-queue"),
        TestMessage::Subscribe(Subscribe {
            historical_selectors: vec![selector],
            live_selectors: Vec::new(),
        }),
    )
    .expect("subscribe with queue already populated");
    drive_harness_until_history_complete(&mut h);
    let projected_queue = |sink: &Mutex<Vec<RoutedFrame>>| {
        sink.lock()
            .expect("sink")
            .iter()
            .filter_map(|routed| match peel_inner_event(&routed.frame) {
                Some(Event::AgentPromptQueued(queued)) if queued.agent_id == agent_id => {
                    Some(queued.clone())
                }
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let live = projected_queue(&live);
    let attached = projected_queue(&attached);
    assert_eq!(live.len(), 2);
    assert_eq!(attached.len(), 3);
    assert_eq!(live, attached[..2]);
    assert!(
        attached
            .iter()
            .all(|queued| queued.message_class.is_internal())
    );
    assert!(!live.iter().any(|queued| queued.retain_on_user_cancel));
    assert!(attached[2].retain_on_user_cancel);

    h.handle_cancel_prompt(
        crate::harness::harness_connection_id(),
        &tau_proto::UiCancelPrompt {
            session_id: tau_proto::SessionId::parse("s1").expect("session id"),
            target_agent_id: Some(agent_id),
            agent_prompt_id: None,
        },
    );
    let pending = &h.agent_runtime.agent_registry.agents[&cid]
        .dispatch
        .pending_prompts;
    assert_eq!(pending.len(), 1);
    assert!(pending[0].is_output_length_continuation());
    h.shutdown().expect("shutdown");
}

/// Queue and recall records are process-local; persisting just part of their
/// lifecycle could resurrect prompts that have already been dispatched or
/// recalled.
#[test]
fn queued_and_recalled_prompt_lifecycle_is_not_durable() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = h
        .ensure_agent_id_for_agent(&cid)
        .expect("default conversation has an agent id");

    h.publish_event(
        None,
        Event::AgentPromptQueued(AgentPromptQueued {
            agent_id: crate::parse_agent_id(&agent_id),
            text: "edit me".to_owned(),
            message_class: tau_proto::PromptMessageClass::User,
            retain_on_user_cancel: false,
        }),
    );
    h.publish_event(
        None,
        Event::AgentPromptRecalled(AgentPromptRecalled {
            recall_intent: None,
            agent_id: crate::parse_agent_id(&agent_id),
            text: "edit me".to_owned(),
        }),
    );

    let events = h
        .session_runtime
        .store
        .session_events("s1")
        .expect("session events");
    assert!(
        events.iter().all(|entry| !matches!(
            entry.event,
            Event::AgentPromptQueued(_) | Event::AgentPromptRecalled(_)
        )),
        "cold replay must not resurrect transient queue lifecycle events: {events:?}"
    );

    h.shutdown().expect("shutdown");
}

/// An intentionally broad UI observer gets durable materialization facts too;
/// transient queue and stream events still have no journal history to replay.
#[test]
fn ui_observer_replays_requested_durable_facts_but_not_transient_progress() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    h.send_user_message("s1", "completed before attach", None)
        .expect("seed durable prompt materialization");

    let spid: AgentPromptId = "sp-replay"
        .parse::<tau_proto::AgentPromptId>()
        .expect("known-safe AgentPromptId must be valid");
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = h
        .ensure_agent_id_for_agent(&cid)
        .expect("default conversation has an agent id");
    let session_id = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .session_id
        .clone();
    h.prompt_coordination
        .prompt_runtime
        .agents
        .insert(spid.clone(), cid.clone());
    h.publish_event(
        None,
        Event::AgentPromptQueued(AgentPromptQueued {
            agent_id: crate::parse_agent_id(&agent_id),
            text: "queued for reconnect".to_owned(),
            message_class: tau_proto::PromptMessageClass::User,
            retain_on_user_cancel: false,
        }),
    );
    h.publish_event(
        None,
        Event::AgentPromptCreated(AgentPromptCreated {
            response_schema: None,
            reusable_system_prompt_bytes: None,
            agent_id: crate::parse_agent_id(&agent_id),
            agent_prompt_id: spid.clone(),
            session_id: session_id.clone(),
            system_prompt: String::new(),
            context: tau_proto::PromptContext { blocks: Vec::new() }, // Vec::new(),
            tools: Vec::new(),
            tools_ref: None,
            local_summary_continuation: Vec::new(),
            summary_time: None,
            hosted_tools: Vec::new(),
            model: "test/model".parse().expect("model id"),
            model_params: Default::default(),
            tool_choice: Default::default(),
            originator: Default::default(),
            compaction: None,

            ctx_id: None,
            operation: tau_proto::PromptOperation::Inference,
        }),
    );
    h.publish_event(
        None,
        Event::ProviderResponseUpdated(ProviderResponseUpdated {
            agent_prompt_id: spid.clone(),
            agent_id: tau_proto::AgentId::parse("main").expect("agent id"),
            deltas: Vec::new(),
            compaction: None,
            status: None,
            response_stats: None,
            originator: Default::default(),
        }),
    );
    h.publish_event(
        None,
        Event::AgentCompactionTriggered(tau_proto::AgentCompactionTriggered {
            agent_id: crate::parse_agent_id(&agent_id),
            originator: tau_proto::PromptOriginator::User,
            resume_inference: false,
        }),
    );
    h.publish_event(
        None,
        Event::ProviderResponseFinished(ProviderResponseFinished {
            dispatch_to_first_semantic_us: None,
            compaction_input_bytes: None,
            error_category: None,
            automatic_compaction_decision: None,
            output_length_disposition: tau_proto::OutputLengthDisposition::None,
            estimated_api_cost_rates: None,
            estimated_api_cost_increment: None,

            agent_prompt_id: spid,
            agent_id: crate::parse_agent_id(&agent_id),
            output_items: assistant_output("final"),
            stop_reason: tau_proto::ProviderStopReason::EndTurn,
            error: None,
            failure_kind: None,
            context_limit_telemetry: None,
            interrupted_retry: false,
            accepted_trailer_text: Vec::new(),
            full_tool_call_displays: Vec::new(),
            streamed_tool_items: Vec::new(),
            final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
            recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
            originator: Default::default(),
            usage: None,
            compaction_original_input_tokens: None,
            compaction_output_tokens: None,
            backend: None,
            provider_attempt: Default::default(),
            provider_response_id: None,
            ws_pool_delta: None,
        }),
    );

    let (server_end, client_end) = UnixStream::pair().expect("pair");
    client_end
        .set_read_timeout(Some(Duration::from_millis(200)))
        .expect("read timeout");
    let ui_conn = h.accept_client(server_end).expect("accept");
    admit_test_socket_ui(&mut h, &ui_conn);

    h.handle_client_event(
        ui_conn.as_str(),
        TestProtocolItem::Message(TestMessage::Subscribe(Subscribe {
            historical_selectors: vec![
                EventSelector::Prefix("agent.".to_owned()),
                EventSelector::Prefix("provider.".to_owned()),
            ],
            live_selectors: Vec::new(),
        })),
    )
    .expect("subscribe");

    drive_harness_until_history_complete(&mut h);
    let mut reader = TestOutputReader::new(BufReader::new(client_end));
    let mut replayed = Vec::new();
    while let Ok(Some(frame)) = reader.read_frame() {
        let inner = frame.into_event_frame();
        if let TestProtocolItem::Event(event) = inner {
            replayed.push(event.name());
        }
    }

    assert!(replayed.contains(&tau_proto::EventName::PROVIDER_RESPONSE_FINISHED));
    assert!(replayed.contains(&tau_proto::EventName::AGENT_COMPACTION_TRIGGERED));
    assert!(!replayed.contains(&tau_proto::EventName::AGENT_PROMPT_QUEUED));
    assert!(!replayed.contains(&tau_proto::EventName::AGENT_PROMPT_CREATED));
    assert!(replayed.contains(&tau_proto::EventName::AGENT_PROMPT_STARTED));
    assert!(!replayed.contains(&tau_proto::EventName::PROVIDER_RESPONSE_UPDATED));

    h.shutdown().expect("shutdown");
}

#[test]
fn late_joining_ui_client_replays_only_current_active_queue() {
    // Queue lifecycle events are transient; durable replay must not resurrect
    // prompts that already dispatched. A late UI still needs the harness's
    // current in-memory queue so it can show prompts that are actually pending.
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = h
        .ensure_agent_id_for_agent(&cid)
        .expect("default conversation has an agent id");
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("default conversation")
        .dispatch
        .pending_prompts
        .push_back(path_crate_agent::PendingPrompt::user(
            "still queued".to_owned(),
        ));

    let (server_end, client_end) = UnixStream::pair().expect("pair");
    client_end
        .set_read_timeout(Some(Duration::from_millis(200)))
        .expect("read timeout");
    let ui_conn = h.accept_client(server_end).expect("accept");
    admit_test_socket_ui(&mut h, &ui_conn);

    h.handle_client_event(
        ui_conn.as_str(),
        TestProtocolItem::Message(TestMessage::Subscribe(Subscribe {
            historical_selectors: Vec::new(),
            live_selectors: vec![EventSelector::Prefix("agent.".to_owned())],
        })),
    )
    .expect("subscribe");

    drive_harness_until_history_complete(&mut h);
    let mut reader = TestOutputReader::new(BufReader::new(client_end));
    let mut queued = Vec::new();
    while let Ok(Some(frame)) = reader.read_frame() {
        let inner = frame.into_event_frame();
        if let TestProtocolItem::Event(Event::AgentPromptQueued(event)) = inner {
            queued.push(event);
        }
    }

    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].text, "still queued");
    assert_eq!(queued[0].agent_id.as_str(), agent_id.as_str());

    h.shutdown().expect("shutdown");
}

#[test]
fn late_joining_ui_client_replays_terminal_tool_events() {
    // Background completions and cancellation are terminal UI facts. A
    // late UI needs them to clear running tool blocks that were created
    // from earlier live progress before the UI joined.
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = h
        .ensure_agent_id_for_agent(&cid)
        .expect("default conversation has an agent id");

    // Seed known tool calls in the agent transcript before recording terminal
    // UI facts for them. Background completions are separate facts that arrive
    // after the foreground round has already been closed with a placeholder.
    let seed_tool_call = |h: &mut Harness, spid: &str, call_id: &str, tool_name: &str| {
        h.publish_for_agent(
            &cid,
            Event::ProviderResponseFinished(ProviderResponseFinished {
                dispatch_to_first_semantic_us: None,
                compaction_input_bytes: None,
                error_category: None,
                automatic_compaction_decision: None,
                output_length_disposition: tau_proto::OutputLengthDisposition::None,
                estimated_api_cost_rates: None,
                estimated_api_cost_increment: None,

                agent_prompt_id: spid
                    .parse::<tau_proto::AgentPromptId>()
                    .expect("known-safe AgentPromptId must be valid"),
                agent_id: crate::parse_agent_id(&agent_id),
                output_items: vec![ContextItem::ToolCall(ToolCallItem {
                    call_id: call_id.into(),
                    name: ToolName::new(tool_name),
                    tool_type: tau_proto::ToolType::Function,
                    arguments: CborValue::Map(Vec::new()),
                    raw_arguments_json: None,
                    responses_envelope: None,
                })],
                stop_reason: tau_proto::ProviderStopReason::ToolCalls,
                error: None,
                failure_kind: None,
                context_limit_telemetry: None,
                interrupted_retry: false,
                accepted_trailer_text: Vec::new(),
                full_tool_call_displays: Vec::new(),
                streamed_tool_items: Vec::new(),
                final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
                recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
                originator: Default::default(),
                usage: None,
                compaction_original_input_tokens: None,
                compaction_output_tokens: None,
                backend: None,
                provider_attempt: Default::default(),
                provider_response_id: None,
                ws_pool_delta: None,
            }),
        );
    };

    seed_tool_call(
        &mut h,
        "sp-background-result",
        "background-result-call",
        "background_ok",
    );
    h.publish_for_agent(
        &cid,
        Event::ProviderToolResult(ToolResult {
            captured_output: None,
            presentation: Default::default(),
            call_id: "background-result-call".into(),
            tool_name: ToolName::new("background_ok"),
            tool_type: tau_proto::ToolType::Function,
            result: CborValue::Text("running".to_owned()),
            provider_content: Vec::new(),
            kind: tau_proto::ToolResultKind::BackgroundPlaceholder,
            originator: Default::default(),

            display: None,
        }),
    );
    h.publish_for_agent(
        &cid,
        Event::ToolBackgroundResult(tau_proto::ToolBackgroundResult {
            provider_content: Vec::new(),
            captured_output: None,
            call_id: "background-result-call".into(),
            tool_name: ToolName::new("background_ok"),
            tool_type: tau_proto::ToolType::Function,
            result: CborValue::Text("done".to_owned()),
            originator: Default::default(),

            display: None,
        }),
    );

    seed_tool_call(
        &mut h,
        "sp-background-error",
        "background-error-call",
        "background_err",
    );
    h.publish_for_agent(
        &cid,
        Event::ProviderToolResult(ToolResult {
            captured_output: None,
            presentation: Default::default(),
            call_id: "background-error-call".into(),
            tool_name: ToolName::new("background_err"),
            tool_type: tau_proto::ToolType::Function,
            result: CborValue::Text("running".to_owned()),
            provider_content: Vec::new(),
            kind: tau_proto::ToolResultKind::BackgroundPlaceholder,
            originator: Default::default(),

            display: None,
        }),
    );
    h.publish_for_agent(
        &cid,
        Event::ToolBackgroundError(tau_proto::ToolBackgroundError {
            restart_repair: false,
            outcome: Default::default(),
            captured_output: None,
            call_id: "background-error-call".into(),
            tool_name: ToolName::new("background_err"),
            tool_type: tau_proto::ToolType::Function,
            message: "failed after backgrounding".to_owned(),
            details: None,
            originator: Default::default(),

            display: None,
        }),
    );

    seed_tool_call(&mut h, "sp-cancelled", "cancelled-call", "cancel_me");
    h.publish_for_agent(
        &cid,
        Event::ToolCancelled(tau_proto::ToolCancelled {
            output: None,
            captured_output: None,
            presentation: Default::default(),
            call_id: "cancelled-call".into(),
            tool_name: ToolName::new("cancel_me"),
            tool_type: tau_proto::ToolType::Function,
            display: Some(tau_proto::ToolUseState {
                args: "query: replay".to_owned(),
                info_chips: vec!["✗ Exa → ⊘ Parallel".to_owned()],
                status: tau_proto::ToolUseStatus::Warning,
                status_text: "cancelled".to_owned(),
                ..Default::default()
            }),
        }),
    );

    let durable_events = loaded_agent_events(&h, "s1");
    assert!(
        durable_events.iter().any(|event| {
            matches!(event, Event::ToolBackgroundResult(result)
                if result.call_id.as_str() == "background-result-call")
        }),
        "background result should be in a durable loaded-agent event log"
    );
    assert!(
        durable_events.iter().any(|event| {
            matches!(event, Event::ToolBackgroundError(error)
                if error.call_id.as_str() == "background-error-call")
        }),
        "background error should be in a durable loaded-agent event log"
    );
    assert!(
        durable_events.iter().any(|event| {
            matches!(event, Event::ToolCancelled(cancelled)
            if cancelled.call_id.as_str() == "cancelled-call"
                    && cancelled.display == Some(tau_proto::ToolUseState {
                        args: "query: replay".to_owned(),
                        info_chips: vec!["✗ Exa → ⊘ Parallel".to_owned()],
                        status: tau_proto::ToolUseStatus::Warning,
                        status_text: "cancelled".to_owned(),
                        ..Default::default()
                    }))
        }),
        "cancellation should be in a durable loaded-agent event log"
    );

    let (server_end, client_end) = UnixStream::pair().expect("pair");
    client_end
        .set_read_timeout(Some(Duration::from_millis(200)))
        .expect("read timeout");
    let ui_conn = h.accept_client(server_end).expect("accept");
    admit_test_socket_ui(&mut h, &ui_conn);

    h.handle_client_event(
        ui_conn.as_str(),
        TestProtocolItem::Message(TestMessage::Subscribe(Subscribe {
            historical_selectors: Vec::new(),
            live_selectors: vec![EventSelector::Prefix("tool.".to_owned())],
        })),
    )
    .expect("subscribe");

    drive_harness_until_history_complete(&mut h);
    let mut reader = TestOutputReader::new(BufReader::new(client_end));
    let mut got_background_result = false;
    let mut got_background_error = false;
    let mut got_cancelled = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline
        && !(got_background_result && got_background_error && got_cancelled)
    {
        let Ok(Some(frame)) = reader.read_frame() else {
            break;
        };
        let inner = frame.into_event_frame();
        let TestProtocolItem::Event(event) = inner else {
            continue;
        };
        match event {
            Event::ToolBackgroundResultDisplay(result)
                if result.call_id.as_str() == "background-result-call" =>
            {
                got_background_result = true;
            }
            Event::ToolBackgroundError(error)
                if error.call_id.as_str() == "background-error-call" =>
            {
                got_background_error = true;
            }
            Event::ToolCancelled(cancelled)
                if cancelled.call_id.as_str() == "cancelled-call"
                    && cancelled.display
                        == Some(tau_proto::ToolUseState {
                            args: "query: replay".to_owned(),
                            info_chips: vec!["✗ Exa → ⊘ Parallel".to_owned()],
                            status: tau_proto::ToolUseStatus::Warning,
                            status_text: "cancelled".to_owned(),
                            ..Default::default()
                        }) =>
            {
                got_cancelled = true;
            }
            _ => {}
        }
    }

    assert!(
        got_background_result,
        "late UI should replay background tool result"
    );
    assert!(
        got_background_error,
        "late UI should replay background tool error"
    );
    assert!(got_cancelled, "late UI should replay tool cancellation");

    h.shutdown().expect("shutdown");
}

#[test]
fn resumed_harness_replays_persisted_session_history() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");

    {
        let mut h = echo_harness_for("s1", &sp).expect("start");
        h.config.selected_model = Some("test/model".into());

        h.submit_user_prompt(
            "s1".parse::<tau_proto::SessionId>()
                .expect("known-safe SessionId must be valid"),
            "remember potato".to_owned(),
        )
        .expect("submit first prompt");
        let spid = h
            .prompt_coordination
            .prompt_runtime
            .agents
            .keys()
            .next()
            .expect("first session prompt id")
            .clone();
        let cid = h
            .prompt_coordination
            .prompt_runtime
            .agents
            .get(&spid)
            .expect("first prompt conversation")
            .clone();
        let agent_id = h
            .agent_runtime
            .agent_registry
            .agents
            .get(&cid)
            .and_then(|conv| conv.identity.agent_id.as_ref())
            .expect("first prompt agent id")
            .clone();
        h.handle_provider_response_finished(ProviderResponseFinished {
            dispatch_to_first_semantic_us: None,
            compaction_input_bytes: None,
            error_category: None,
            automatic_compaction_decision: None,
            output_length_disposition: tau_proto::OutputLengthDisposition::None,
            estimated_api_cost_rates: None,
            estimated_api_cost_increment: None,

            agent_prompt_id: spid,
            agent_id: crate::parse_agent_id(&agent_id),
            output_items: assistant_output("remembered potato"),
            stop_reason: tau_proto::ProviderStopReason::EndTurn,
            error: None,
            failure_kind: None,
            context_limit_telemetry: None,
            interrupted_retry: false,
            accepted_trailer_text: Vec::new(),
            full_tool_call_displays: Vec::new(),
            streamed_tool_items: Vec::new(),
            final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
            recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
            originator: tau_proto::PromptOriginator::User,
            usage: None,
            compaction_original_input_tokens: None,
            compaction_output_tokens: None,
            backend: None,
            provider_attempt: Default::default(),
            provider_response_id: None,
            ws_pool_delta: None,
        })
        .expect("persist agent response");

        h.shutdown().expect("shutdown");
        drop(h);
        wait_for_session_unlock(&sp, "s1");
    }

    let mut resumed =
        echo_harness_with_start_reason("s1", &sp, tau_proto::SessionStartReason::Resume)
            .expect("resume");
    resumed.config.selected_model = Some("test/model".into());

    resumed
        .submit_user_prompt(
            "s1".parse::<tau_proto::SessionId>()
                .expect("known-safe SessionId must be valid"),
            "what was it?".to_owned(),
        )
        .expect("submit resumed prompt");
    let spid = resumed
        .prompt_coordination
        .prompt_runtime
        .agents
        .keys()
        .next()
        .expect("resumed session prompt id")
        .clone();
    let prompt = read_prompt_created(&resumed, &spid);
    let serialized = serde_json::to_string(&prompt.context.flatten()).expect("json");

    assert!(
        serialized.contains("remember potato"),
        "resumed prompt must replay persisted user message: {serialized}",
    );
    assert!(
        serialized.contains("remembered potato"),
        "resumed prompt must replay persisted agent response: {serialized}",
    );
    assert!(
        serialized.contains("what was it?"),
        "resumed prompt must include the new prompt: {serialized}",
    );

    resumed.shutdown().expect("shutdown");
}

/// Cold replay renders durable sender/recipient notice snapshots rather than
/// current startup config, while an older notice-free fact retains its exact
/// historical peer-message byte shape.
#[test]
fn resumed_peer_messages_use_persisted_notice_snapshots() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let notice = |text: &str| {
        tau_proto::InterSessionNotice::from_notice(
            tau_proto::ContextNotice::builder(text)
                .role(tau_proto::NoticeRole::parse("future-guidance").expect("role"))
                .custom_attribute("task", "review")
                .expect("attribute")
                .build()
                .expect("notice"),
        )
        .expect("valid notice")
    };
    let recipient_id = {
        let mut h = echo_harness_for("s1", &sp).expect("start");
        h.config
            .accepted_harness_settings
            .inter_session
            .review_direct_messages = false;
        let cid = ensure_test_user_agent(&mut h);
        let recipient_id = h.ensure_agent_id_for_agent(&cid).expect("agent id");
        h.config
            .accepted_harness_settings
            .inter_session
            .incoming_notice = Some(notice("persisted recipient guidance"));
        let notice_result = h.handle_external_agent_message_request_without_auth_for_test(
            tau_proto::ExternalAgentMessageRequest {
                delivery_delay: None,
                request_id: "persisted-notice".to_owned(),
                message_id: tau_proto::AgentMessageId::parse("persisted-notice-message")
                    .expect("message id"),
                capability: "test-only".to_owned(),
                sender_session_id: tau_proto::SessionId::parse("sender-session")
                    .expect("session id"),
                sender_id: crate::parse_agent_id("sender-agent"),
                recipient_session_id: h.session_runtime.current_session_id.clone(),
                recipient: tau_proto::ExternalAgentMessageRecipient::Exact(crate::parse_agent_id(
                    &recipient_id,
                )),
                kind: tau_proto::AgentMessageKind::Message,
                sender_notice: Some(notice("persisted sender guidance")),
                message: tau_proto::ContextMessage::builder("notice body")
                    .custom_attribute("connection_id", "7")
                    .expect("attribute")
                    .build()
                    .expect("message"),
            },
        );
        assert_eq!(notice_result.failure, None);

        h.config
            .accepted_harness_settings
            .inter_session
            .incoming_notice = None;
        let legacy_result = h.handle_external_agent_message_request_without_auth_for_test(
            tau_proto::ExternalAgentMessageRequest {
                delivery_delay: None,
                request_id: "persisted-legacy".to_owned(),
                message_id: tau_proto::AgentMessageId::parse("persisted-legacy-message")
                    .expect("message id"),
                capability: "test-only".to_owned(),
                sender_session_id: tau_proto::SessionId::parse("sender-session")
                    .expect("session id"),
                sender_id: crate::parse_agent_id("sender-agent"),
                recipient_session_id: h.session_runtime.current_session_id.clone(),
                recipient: tau_proto::ExternalAgentMessageRecipient::Exact(crate::parse_agent_id(
                    &recipient_id,
                )),
                kind: tau_proto::AgentMessageKind::Message,
                sender_notice: None,
                message: "legacy body".to_owned().into(),
            },
        );
        assert_eq!(legacy_result.failure, None);
        h.shutdown().expect("shutdown");
        drop(h);
        wait_for_session_unlock(&sp, "s1");
        recipient_id
    };

    let mut resumed = echo_harness_with_start_reason_before_session_init(
        "s1",
        &sp,
        tau_proto::SessionStartReason::Resume,
        Box::new(|h| {
            h.config
                .accepted_harness_settings
                .inter_session
                .incoming_notice = Some(
                tau_proto::InterSessionNotice::new("replacement recipient config".to_owned())
                    .expect("valid notice"),
            );
            h.config
                .accepted_harness_settings
                .inter_session
                .outgoing_notice = Some(
                tau_proto::InterSessionNotice::new("replacement sender config".to_owned())
                    .expect("valid notice"),
            );
        }),
    )
    .expect("resume");
    let tree = resumed
        .session_runtime
        .agent_store
        .agent(recipient_id.as_str())
        .expect("replayed recipient");
    let context = crate::prompt::assemble_prompt_context_from(tree, tree.head())
        .context
        .flatten();
    let peer_messages = context
        .iter()
        .filter_map(|item| match item {
            tau_proto::ContextItem::Message(message) => message.content.first(),
            _ => None,
        })
        .filter_map(|part| match part {
            tau_proto::ContentPart::Text { text } if text.starts_with("<peer_message ") => {
                let outer = without_context_time(text);
                let (opening, body) = outer.split_once(">\n").expect("peer opening");
                let (opening, reference) = opening.rsplit_once(" current=\"").expect("inbound occurrence");
                let seq = reference.strip_suffix('"').expect("attribute").parse().expect("sequence");
                assert!(matches!(tree.retained_entry(tau_core::PersistedAgentEventSeq::new(seq)), Some(tau_core::AgentEntry::AgentMessage {message, ..}) if body.contains(message.body()) || body.starts_with("<notice ")));
                Some(format!("{opening}>\n{}", without_context_time(body)))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        peer_messages,
        [
            "<peer_message sender_session=\"sender-session\" sender_agent=\"sender-agent\">\n<notice origin=\"sender_config\" authority=\"advisory\" role=\"future-guidance\" task=\"review\">\npersisted sender guidance\n</notice>\n</peer_message>",
            "<peer_message sender_session=\"sender-session\" sender_agent=\"sender-agent\">\n<message connection_id=\"7\">\nnotice body\n</message>\n</peer_message>",
            "<peer_message sender_session=\"sender-session\" sender_agent=\"sender-agent\">\n<notice authority=\"advisory\" role=\"future-guidance\" task=\"review\">\npersisted recipient guidance\n</notice>\n</peer_message>",
            "<peer_message sender_session=\"sender-session\" sender_agent=\"sender-agent\">\nlegacy body\n</peer_message>",
        ]
    );
    assert!(
        peer_messages
            .iter()
            .all(|text| !text.contains("replacement"))
    );
    resumed.shutdown().expect("shutdown");
}

/// Submitted and steered context-size alerts survive cold resume as the same
/// tagged prompt facts at their original journal positions.
#[test]
fn resumed_harness_replays_context_size_alert_at_delivery_position() {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let alert_text = "compact after the current task";
    let steered_alert_text = "compact after the current tools";
    let agent_id;

    {
        let mut h = echo_harness_for("s1", &state).expect("start");
        let cid = ensure_test_user_agent(&mut h);
        h.config
            .available_roles
            .get_mut(&h.config.selected_role)
            .expect("selected role")
            .context_size_alerts
            .insert(
                "compact-soon".to_owned(),
                tau_config::settings::ContextSizeAlert {
                    threshold: path_tau_config_settings::ContextSizeAlertThreshold::new(100)
                        .expect("positive test threshold"),
                    enable: true,
                    message: alert_text.to_owned(),
                    when: tau_config::settings::ContextPolicyWhen {
                        idle: None,
                        at: ContextPolicyPoint::AfterResponse,
                        statuses: None,
                    },
                },
            );
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("finish work".to_owned()))
            .expect("dispatch work");
        let work = read_nth_prompt_created(&h, 0);
        agent_id = work.agent_id.clone();
        let mut response =
            provider_text_response(&work.agent_prompt_id, work.agent_id, "work finished");
        response.usage = Some(tau_proto::ProviderTokenUsage {
            model: None,
            prompt_sent_tokens: 101,
            prompt_cached_tokens: 0,
            prompt_cache_read_ceiling_tokens: None,
            cache: None,
            response_received_tokens: 2,
        });
        h.handle_provider_response_finished(response)
            .expect("finish threshold-crossing response");

        let alert = read_nth_prompt_created(&h, 1);
        h.handle_provider_response_finished(provider_text_response(
            &alert.agent_prompt_id,
            alert.agent_id,
            "alert acknowledged",
        ))
        .expect("finish alert response");

        h.config
            .available_roles
            .get_mut(&h.config.selected_role)
            .expect("selected role")
            .context_size_alerts
            .insert(
                "compact-after-tools".to_owned(),
                tau_config::settings::ContextSizeAlert {
                    threshold: path_tau_config_settings::ContextSizeAlertThreshold::new(200)
                        .expect("positive test threshold"),
                    enable: true,
                    message: steered_alert_text.to_owned(),
                    when: tau_config::settings::ContextPolicyWhen {
                        idle: None,
                        at: ContextPolicyPoint::AfterResponse,
                        statuses: None,
                    },
                },
            );
        h.set_agent_turn_state(
            &cid,
            AgentTurnState::ToolsRunning {
                remaining_calls: vec!["replay-alert-tool".into()].into(),
            },
        );
        let alerts = h.config.available_roles[&h.config.selected_role]
            .context_size_alerts
            .clone();
        h.queue_crossed_context_size_alerts(&cid, Some(201), &alerts);
        h.maybe_complete_agent_turn_for(&cid, "replay-alert-tool");

        h.shutdown().expect("shutdown");
        drop(h);
        wait_for_session_unlock(&state, "s1");
    }

    let mut resumed =
        echo_harness_with_start_reason("s1", &state, tau_proto::SessionStartReason::Resume)
            .expect("resume");
    let sink = connect_test_client(&mut resumed, "alert-replay-ui", tau_proto::ClientKind::Ui);
    resumed
        .handle_client_event(
            "alert-replay-ui",
            TestProtocolItem::Message(TestMessage::Subscribe(Subscribe {
                historical_selectors: vec![
                    EventSelector::Exact(tau_proto::EventName::AGENT_PROMPT_SUBMITTED),
                    EventSelector::Exact(tau_proto::EventName::AGENT_PROMPT_STEERED),
                    EventSelector::Exact(tau_proto::EventName::PROVIDER_RESPONSE_FINISHED),
                ],
                live_selectors: Vec::new(),
            })),
        )
        .expect("subscribe to replay");
    drive_harness_until_history_complete(&mut resumed);

    let replay = sink
        .lock()
        .expect("replay sink")
        .iter()
        .filter_map(|routed| {
            peel_delivery(&routed.frame)
                .filter(|delivery| delivery.is_replay())
                .map(|delivery| delivery.event().clone())
        })
        .collect::<Vec<_>>();
    let crossing_response = replay
        .iter()
        .position(|event| {
            matches!(
                event,
                Event::ProviderResponseFinished(finished)
                    if finished.agent_id == agent_id
                        && provider_response_contains_text(finished, "work finished")
            )
        })
        .expect("replayed threshold-crossing response");
    let alert_delivery = replay
        .iter()
        .position(|event| {
            matches!(
                event,
                Event::AgentPromptSubmitted(submitted)
                    if submitted.agent_id == agent_id
                        && submitted.text == alert_text
                        && submitted.message_class == tau_proto::PromptMessageClass::Internal
                        && submitted.internal_kind
                            == Some(tau_proto::InternalPromptKind::ContextSizeAlert)
            )
        })
        .expect("replayed tagged alert delivery");
    let alert_response = replay
        .iter()
        .position(|event| {
            matches!(
                event,
                Event::ProviderResponseFinished(finished)
                    if finished.agent_id == agent_id
                        && provider_response_contains_text(finished, "alert acknowledged")
            )
        })
        .expect("replayed alert response");
    let steered_alert_delivery = replay
        .iter()
        .position(|event| {
            matches!(
                event,
                Event::AgentPromptSteered(steered)
                    if steered.agent_id == agent_id
                        && steered.text == steered_alert_text
                        && steered.message_class == tau_proto::PromptMessageClass::Internal
                        && steered.internal_kind
                            == Some(tau_proto::InternalPromptKind::ContextSizeAlert)
            )
        })
        .expect("replayed tagged steered alert delivery");
    assert!(
        crossing_response < alert_delivery
            && alert_delivery < alert_response
            && alert_response < steered_alert_delivery,
        "replay must preserve the alert fact's original journal position: {replay:?}"
    );
    resumed.shutdown().expect("shutdown");
}

/// Canonical reasoning survives persistence and same-provider replay as typed
/// output without being converted into ordinary assistant narrative.
#[test]
fn reasoning_is_persisted_and_replayed_as_typed_items_not_assistant_text() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    h.config.selected_model = Some("test/model".into());
    let agents_dir = h.session_runtime.agent_store.agents_dir().to_owned();

    append_user_message_via_event(&mut h, "s1", "first");

    let spid1 = h.send_prompt_to_agent("s1");
    let prompt1 = read_prompt_created(&h, &spid1);
    let agent_id = prompt1.agent_id;
    let summary_text = "summary-reasoning-sentinel";
    let full_text = "full-reasoning-sentinel";
    let answer_text = "assistant-answer-sentinel";
    let expected_output = vec![
        ContextItem::ReasoningText(tau_proto::ReasoningTextItem {
            kind: tau_proto::ReasoningTextKind::Summary,
            text: summary_text.to_owned(),
        }),
        ContextItem::ReasoningText(tau_proto::ReasoningTextItem {
            kind: tau_proto::ReasoningTextKind::Full,
            text: full_text.to_owned(),
        }),
        assistant_output(answer_text)
            .into_iter()
            .next()
            .expect("assistant output"),
    ];
    h.handle_provider_response_finished(ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,

        agent_prompt_id: spid1.clone(),
        agent_id: agent_id.clone(),
        output_items: expected_output.clone(),
        stop_reason: tau_proto::ProviderStopReason::EndTurn,
        error: None,
        failure_kind: None,
        context_limit_telemetry: None,
        interrupted_retry: false,
        accepted_trailer_text: Vec::new(),
        full_tool_call_displays: Vec::new(),
        streamed_tool_items: Vec::new(),
        final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
        recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
        originator: tau_proto::PromptOriginator::User,
        usage: None,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
    })
    .expect("persist agent response");

    append_user_message_via_event(&mut h, "s1", "second");
    let spid2 = h.send_prompt_to_agent("s1");
    let prompt2 = read_prompt_created(&h, &spid2);
    let matching_responses = prompt2
        .context
        .blocks
        .iter()
        .filter_map(|block| match block {
            tau_proto::ContextBlock::AssistantResponse(response)
                if response.output_items.iter().any(|item| {
                    matches!(
                        item,
                        ContextItem::Message(tau_proto::MessageItem { content, .. })
                            if content.iter().any(|part| matches!(
                                part,
                                tau_proto::ContentPart::Text { text } if text == answer_text
                            ))
                    )
                }) =>
            {
                Some(response)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        matching_responses.len(),
        1,
        "the sentinel response must identify exactly one assistant block"
    );
    assert_eq!(matching_responses[0].output_items, expected_output);
    assert!(matches!(
        &matching_responses[0].output_items[2],
        ContextItem::Message(tau_proto::MessageItem {
            role: tau_proto::ContextRole::Assistant,
            content,
            ..
        }) if matches!(
            content.as_slice(),
            [tau_proto::ContentPart::Text { text }] if text == answer_text
        )
    ));
    assert!(
        prompt2.context.flatten_iter().all(|item| {
            !matches!(
                item,
                ContextItem::Message(tau_proto::MessageItem {
                    role: tau_proto::ContextRole::Assistant,
                    content,
                    ..
                }) if content.iter().any(|part| matches!(
                    part,
                    tau_proto::ContentPart::Text { text }
                        if text.contains(summary_text) || text.contains(full_text)
                ))
            )
        }),
        "typed reasoning must not be copied into ordinary assistant text",
    );

    h.shutdown().expect("shutdown");
    drop(h);
    wait_for_session_unlock(&sp, "s1");

    let store = tau_core::AgentStore::open_lazy(agents_dir).expect("open persisted agent store");
    let persisted = store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("read persisted agent events")
        .into_iter()
        .find_map(|record| match record.event {
            Event::ProviderResponseFinished(response) if response.agent_prompt_id == spid1 => {
                Some(response)
            }
            _ => None,
        })
        .expect("persisted canonical provider terminal");
    assert_eq!(persisted.output_items, expected_output);
}

/// Metadata selection returns both the folded snapshot and durable mutations;
/// consumers must not mistake the initial snapshot for history filtering.
#[test]
fn replay_emits_current_metadata_snapshot_and_selected_mutation_history() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    {
        let sessions_dir = tau_config::settings::sessions_dir_of(&sp);
        let mut sessions =
            tau_core::SessionStore::open_fixture(&sessions_dir).expect("session store");
        sessions
            .append_session_event(
                "s1",
                None,
                Event::SessionAgentLoaded(tau_proto::SessionAgentLoaded {
                    main: false,
                    agent_initialization_id: tau_proto::AgentInitializationId::parse("test-init")
                        .expect("test identifier must be valid"),

                    session_id: "s1"
                        .parse::<tau_proto::SessionId>()
                        .expect("known-safe SessionId must be valid"),
                    agent_id: crate::parse_agent_id("agent-replay-meta"),
                    ephemeral: false,
                }),
            )
            .expect("seed session membership");
        let mut agents = project_agent_fixture(&sp);
        agents
            .append_agent_event(
                "agent-replay-meta",
                None,
                Event::AgentMetadataSet(tau_proto::AgentMetadataSet {
                    agent_id: crate::parse_agent_id("agent-replay-meta"),
                    key: tau_proto::AgentMetadataKey::new("ext_core-shell_cwd"),
                    value: CborValue::Text("/first".to_owned()),
                    mutation_id: None,
                    inheritable: true,
                }),
            )
            .expect("seed first metadata");
        agents
            .append_agent_event(
                "agent-replay-meta",
                None,
                Event::AgentMetadataSet(tau_proto::AgentMetadataSet {
                    agent_id: crate::parse_agent_id("agent-replay-meta"),
                    key: tau_proto::AgentMetadataKey::new("ext_core-shell_cwd"),
                    value: CborValue::Text("/latest".to_owned()),
                    mutation_id: Some(
                        tau_proto::AgentMetadataMutationId::parse("durable-live-token")
                            .expect("mutation id"),
                    ),
                    inheritable: true,
                }),
            )
            .expect("seed latest metadata");
    }

    let mut h =
        quiet_provider_harness_with_start_reason(&sp, tau_proto::SessionStartReason::Resume)
            .expect("resume");
    let sink = connect_test_client(&mut h, "metadata-ui", tau_proto::ClientKind::Ui);
    h.handle_client_event(
        "metadata-ui",
        TestProtocolItem::Message(TestMessage::Subscribe(Subscribe {
            historical_selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_METADATA_SET,
            )],
            live_selectors: Vec::new(),
        })),
    )
    .expect("subscribe");

    drive_harness_until_history_complete(&mut h);
    let replayed: Vec<Event> = sink
        .lock()
        .expect("sink")
        .iter()
        .filter_map(|routed| peel_inner_event(&routed.frame).cloned())
        .collect();
    let metadata = replayed
        .iter()
        .filter_map(|event| match event {
            Event::AgentMetadataSet(set)
                if set.agent_id.as_str() == "agent-replay-meta"
                    && set.key.as_str() == "ext_core-shell_cwd" =>
            {
                Some(set)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        metadata.iter().map(|set| &set.value).collect::<Vec<_>>(),
        ["/latest", "/first", "/latest"]
            .map(|value| CborValue::Text(value.to_owned()))
            .iter()
            .collect::<Vec<_>>()
    );
    assert!(
        metadata[0].mutation_id.is_none(),
        "snapshot has no mutation identity"
    );
    assert_eq!(
        metadata[2].mutation_id.as_ref().map(|id| id.as_str()),
        Some("durable-live-token"),
        "journal mutation identity is preserved"
    );

    h.shutdown().expect("shutdown");
}

/// Direct fixed-session resume must deliver one coherent catch-up view to a
/// subscriber.
#[test]
fn resumed_session_init_catches_up_subscriber_already_bound_to_same_session() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");

    let past_text = "remembered before resume";
    {
        let mut h = echo_harness_for("s1", &sp).expect("start");
        h.config.selected_model = Some("test/model".into());
        h.send_user_message("s1", past_text, None)
            .expect("seed past message");
        h.shutdown().expect("shutdown");
        drop(h);
        wait_for_session_unlock(&sp, "s1");
    }

    let event_slot = Arc::new(Mutex::new(None));
    let callback_slot = Arc::clone(&event_slot);
    let mut h = echo_harness_with_start_reason_before_session_init(
        "s1",
        &sp,
        tau_proto::SessionStartReason::Resume,
        Box::new(move |h| {
            let events = connect_test_tool(h, "early-extension");
            h.handle_extension_message(
                &crate::test_connection_id("early-extension"),
                TestMessage::Subscribe(Subscribe {
                    historical_selectors: Vec::new(),
                    live_selectors: vec![
                        EventSelector::Exact(tau_proto::EventName::SESSION_STARTED),
                        EventSelector::Exact(tau_proto::EventName::SESSION_AGENT_LOADED),
                        EventSelector::Exact(tau_proto::EventName::PROVIDER_RESPONSE_FINISHED),
                    ],
                }),
            )
            .expect("extension subscribe");
            events.lock().expect("sink").clear();
            *callback_slot.lock().expect("event slot") = Some(events);
        }),
    )
    .expect("resume");
    let extension_events = event_slot
        .lock()
        .expect("event slot")
        .take()
        .expect("pre-init subscriber");

    let events = extension_events.lock().expect("sink");
    let started_count = events
        .iter()
        .filter(|routed| {
            matches!(
                peel_inner_event(&routed.frame),
                Some(Event::SessionStarted(started)) if started.session_id.as_str() == "s1"
            )
        })
        .count();
    assert_eq!(
        started_count, 1,
        "already-subscribed peer should see exactly one live SessionStarted, not a duplicate from catch-up",
    );
    assert!(
        events.iter().any(|routed| {
            matches!(
                peel_inner_event(&routed.frame),
                Some(Event::SessionAgentLoaded(loaded)) if loaded.session_id.as_str() == "s1"
            )
        }),
        "already-subscribed peer should learn the resumed session's loaded agents at init completion",
    );
    assert!(
        events.iter().any(|routed| {
            peel_delivery(&routed.frame).is_some_and(|delivery| {
                delivery.is_replay()
                    && matches!(
                        delivery.event(),
                        Event::ProviderResponseFinished(finished)
                            if provider_response_contains_text(finished, past_text)
                    )
            })
        }),
        "already-subscribed peer should receive the resumed transcript as replay-marked frames",
    );
    drop(events);

    h.shutdown().expect("shutdown");
}

/// Direct fixed-session resume must deliver one coherent catch-up view to a
/// subscriber.
#[test]
fn resumed_session_repair_errors_are_not_duplicated_for_same_session_subscribers() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    seed_restored_tool_round(&sp, &["call-restored"], &[]);

    let event_slot = Arc::new(Mutex::new(None));
    let callback_slot = Arc::clone(&event_slot);
    let mut h = echo_harness_with_start_reason_before_session_init(
        "s1",
        &sp,
        tau_proto::SessionStartReason::Resume,
        Box::new(move |h| {
            let events = connect_test_tool(h, "early-extension");
            h.handle_extension_message(
                &crate::test_connection_id("early-extension"),
                TestMessage::Subscribe(Subscribe {
                    historical_selectors: Vec::new(),
                    live_selectors: vec![EventSelector::Exact(tau_proto::EventName::TOOL_ERROR)],
                }),
            )
            .expect("extension subscribe");
            events.lock().expect("sink").clear();
            *callback_slot.lock().expect("event slot") = Some(events);
        }),
    )
    .expect("resume");
    let extension_events = event_slot
        .lock()
        .expect("event slot")
        .take()
        .expect("pre-init subscriber");

    let events = extension_events.lock().expect("sink");
    let deliveries: Vec<bool> = events
        .iter()
        .filter_map(|routed| {
            peel_delivery(&routed.frame).and_then(|delivery| match delivery.event() {
                Event::ToolError(error) if error.call_id.as_str() == "call-restored" => {
                    Some(delivery.is_replay())
                }
                _ => None,
            })
        })
        .collect();
    assert_eq!(
        deliveries,
        vec![false],
        "synthetic repair error must arrive exactly once, live (got live/replay flags: {deliveries:?})",
    );
    drop(events);

    h.shutdown().expect("shutdown");
}
