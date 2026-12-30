//! Main-only capability tests exercise identity rather than role or parent
//! shape.

use tau_proto::{
    BridgeReceiverMode as Mode, BridgeReceiverOutcome as Outcome, BridgeReceiverRequest,
    BridgeReceiverTarget, BridgeReceiverUnavailable,
};

use super::*;

/// Resolve a main-constrained bridge receiver through authenticated admission.
fn resolve(h: &mut Harness, role: Option<&str>, mode: Mode) -> Outcome {
    h.resolve_bridge_receiver(
        &crate::test_connection_id("bridge"),
        &BridgeReceiverRequest {
            request_id: "main-receiver".to_owned(),
            session_id: h.session_runtime.current_session_id.clone(),
            role: role.map(str::to_owned),
            target: BridgeReceiverTarget::CanonicalMain,
            mode,
        },
        &h.current_extension_frame_admission(),
    )
}

/// Register an aliased, explicitly re-enabled tool to challenge the final veto.
fn register_restricted_tool(h: &mut Harness) -> ToolSpec {
    let spec = register_aliased_tool(h);
    h.config.tool_policy.canonical_main_only = vec![spec.name.clone()];
    spec
}

/// Provision the aliased tool without changing the configured identity policy.
fn register_aliased_tool(h: &mut Harness) -> ToolSpec {
    connect_ready_message_publisher(h, "bridge", "test-bridge");
    let mut spec = super::dispatch::shared_test_tool_spec("bot_zulip_send");
    spec.model_visible_name = Some(ToolName::new("bot_dm"));
    h.tool_routing
        .registry
        .register(&crate::test_connection_id("bridge"), spec.clone());
    h.config
        .available_roles
        .get_mut("engineer")
        .expect("role")
        .enable_tools = vec![spec.name.clone()];
    spec
}

/// Profile-loaded restrictions reach real harness construction and both final
/// vetoes without granting access to a same-role worker or stale prompt.
#[test]
fn canonical_main_profile_policy_reaches_visibility_and_dispatch() {
    let td = TempDir::new().expect("tempdir");
    std::fs::create_dir(td.path().join("config")).expect("config directory");
    std::fs::write(
        td.path().join("config/harness.yaml"),
        r#"
default_profile: manager
profiles:
  manager:
    tool_policy:
      canonical_main_only: [bot_zulip_send]
"#,
    )
    .expect("profile fixture");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    configure_main_role(&mut h, "engineer");
    let spec = register_aliased_tool(&mut h);
    let worker = h.create_durable_user_agent("s1".parse().expect("session"), "engineer");
    let main = h.ensure_main_agent().expect("ensure").expect("main");
    assert_tool_access(&mut h, &spec, &worker, false);
    assert_tool_access(&mut h, &spec, &main, true);
    h.shutdown().expect("shutdown");
}

/// Route and peer consent already reject non-main callers in their handlers.
/// Neither a role grant nor a frozen tool list should offer that call path.
#[test]
#[cfg(feature = "codemode-integration-tests")]
fn routing_controls_are_only_callable_by_canonical_main() {
    let td = TempDir::new().expect("state");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    h.install_internal_tool_handlers(crate::worker_builtins::builtin_handlers());
    let control_names = ["route", "session_connect"];
    let role = h.config.selected_role.clone();
    h.config
        .available_roles
        .get_mut(&role)
        .expect("role")
        .enable_tools
        .extend(control_names.map(ToolName::new));
    let model = h.config.selected_model.clone().expect("model");
    let session = h.session_runtime.current_session_id.clone();
    let worker = h.create_durable_user_agent(session, &role);
    assert!(h.main_agent_id().is_none());
    let (rendered_tools, _) = h
        .prepare_prompt_surface_for_preview(&role, &worker, &model)
        .expect("ordinary preview")
        .into_tool_surface();
    assert!(
        rendered_tools
            .iter()
            .all(|tool| !control_names.contains(&tool.name.as_str()))
    );

    configure_main_role(&mut h, &role);
    let main = h.ensure_main_agent().expect("ensure").expect("main");
    let (tools, _) = h
        .prepare_tool_surface_for_dispatch(&role, &main, &model)
        .expect("main surface");
    for name in control_names {
        assert!(tools.iter().any(|tool| tool.name == name), "missing {name}");
        let spec = h
            .tool_routing
            .registry
            .resolve_provider(name)
            .expect("control registered")
            .tool
            .clone();
        assert_tool_access_for_role(&mut h, &role, &spec, &worker, false);
    }
    h.shutdown().expect("shutdown");
}

/// The coordinator gets both trace tools through one group, while an
/// export-only identity restriction still blocks both tools for ordinary
/// agents.
#[test]
fn coordinator_trace_group_respects_export_canonical_main_restriction() {
    let td = TempDir::new().expect("state");
    std::fs::create_dir(td.path().join("config")).expect("config directory");
    std::fs::write(
        td.path().join("config/harness.yaml"),
        r#"
tool_policy:
  canonical_main_only: [agent_trace_export]
agents:
  role_groups:
    coordination:
      tools: []
      enable_tool_groups: [agent_tracing]
      roles:
        coordinator:
          main_priority: 10
"#,
    )
    .expect("trace group fixture");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let worker = h.create_durable_user_agent("s1".parse().expect("session"), "coordinator");
    let main = h.ensure_main_agent().expect("ensure").expect("main");
    let model = h.config.selected_model.clone().expect("model");
    let (tools, _) = h
        .prepare_tool_surface_for_dispatch("coordinator", &main, &model)
        .expect("surface");
    for name in ["agent_trace_export", "agent_trace_summary"] {
        assert!(tools.iter().any(|tool| tool.name == name), "missing {name}");
        let spec = h
            .tool_routing
            .registry
            .resolve_provider(name)
            .expect("trace tool registered")
            .tool
            .clone();
        assert_tool_access_for_role(&mut h, "coordinator", &spec, &worker, false);
    }
    h.shutdown().expect("shutdown");
}

/// Exercise visibility and actual dispatch, including a stale privileged
/// snapshot.
fn assert_tool_access(h: &mut Harness, spec: &ToolSpec, id: &AgentId, allowed: bool) {
    assert_tool_access_for_role(h, "engineer", spec, id, allowed);
}

/// Check the provider surface for the given role and the final dispatch veto.
fn assert_tool_access_for_role(
    h: &mut Harness,
    role: &str,
    spec: &ToolSpec,
    id: &AgentId,
    allowed: bool,
) {
    let model = h.config.selected_model.clone().expect("model");
    let (tools, _) = h
        .prepare_tool_surface_for_dispatch(role, id, &model)
        .expect("surface");
    assert_eq!(tools.iter().any(|tool| tool.name == spec.name), allowed);
    let call_id = ToolCallId::new(format!("main-only-{id}-{}-{allowed}", spec.name));
    let prompt =
        tau_proto::AgentPromptId::parse(format!("stale-{id}-{}", spec.name)).expect("prompt id");
    h.prompt_coordination
        .prompt_runtime
        .tool_specs
        .insert(prompt.clone(), vec![spec.clone()]);
    h.prompt_coordination
        .prompt_runtime
        .record_tool_call_prompt(call_id.clone(), prompt);
    h.execute_agent_tool_call(
        id,
        &AgentToolCall {
            call_ref: None,
            id: call_id.clone(),
            name: spec
                .model_visible_name
                .clone()
                .unwrap_or_else(|| spec.name.clone()),
            tool_type: tau_proto::ToolType::Function,
            arguments: CborValue::Map(Vec::new()),
        },
    )
    .expect("dispatch");
    assert_eq!(
        h.tool_routing
            .tool_runtime
            .pending_tool_providers
            .contains_key(&call_id),
        allowed,
    );
    assert_eq!(
        super::dispatch::event_log_count(h, |event| matches!(
            event, Event::ProviderToolError(error) if error.call_id == call_id
                && error.message.contains("restricted to the available canonical session main")
        )) > 0,
        !allowed
    );
}

/// Same-role workers, tool children, legacy ordinary bootstrap and pending
/// candidates cannot inherit main capabilities; retained main alone keeps
/// access after cold replay.
#[test]
fn canonical_main_tools_reject_other_identities_and_survive_cold_replay() {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let (main, ordinary, child, bootstrap) = {
        let mut h = quiet_provider_harness(&state).expect("harness");
        configure_main_role(&mut h, "engineer");
        let spec = register_restricted_tool(&mut h);
        let ordinary = h.create_durable_user_agent("s1".parse().expect("session"), "engineer");
        h.session_runtime.current_session_state.main_candidate = Some(ordinary.clone());
        assert!(h.is_main_agent_load(&ordinary));
        assert!(h.main_agent_id().is_none());
        assert_tool_access(&mut h, &spec, &ordinary, false);
        assert_eq!(
            resolve(
                &mut h,
                None,
                Mode::Ensure {
                    preferred_agent_id: None
                }
            ),
            Outcome::Unavailable {
                reason: BridgeReceiverUnavailable::NotReady
            }
        );
        assert!(h.main_agent_id().is_none());
        h.session_runtime.current_session_state.main_candidate = None;

        let call = ToolCallId::new("child-start");
        h.tool_routing
            .tool_runtime
            .tool_agents
            .insert(call.clone(), ordinary.clone());
        let pending = h
            .prepare_start_agent_request(
                crate::harness::harness_connection_id(),
                tau_proto::StartAgentRequest {
                    query_id: "child".to_owned(),
                    instruction: String::new(),
                    role: Some("engineer".to_owned()),
                    tool_call_id: Some(call),
                    trusted_internal_spans: vec![],
                    input_stats: Default::default(),
                    task_name: None,
                    parent_agent: Some(ordinary.clone()),
                },
            )
            .expect("prepare")
            .expect("child");
        let child = pending.cid.clone();
        h.start_agent_request_inner(pending, false, None, false, None)
            .expect("start");

        h.try_create_durable_user_agent_with_parent(
            h.session_runtime.current_session_id.clone(),
            "engineer",
            None,
            vec![tau_proto::AgentInitialMetadata {
                key: tau_proto::AgentMetadataKey::new(
                    crate::harness::subagents_tool::BOOTSTRAP_PROMPT_AGENT_METADATA_KEY,
                ),
                value: CborValue::Text("bot-bootstrap".to_owned()),
                inheritable: false,
            }],
        )
        .expect("seed legacy ordinary bootstrap history");
        let bootstrap = h
            .bootstrap_agent_for_id("bot-bootstrap")
            .expect("scan")
            .expect("id");
        let main = h.ensure_main_agent().expect("ensure").expect("main");
        for id in [&ordinary, &child, &bootstrap] {
            assert_tool_access(&mut h, &spec, id, false);
            assert_eq!(
                resolve(
                    &mut h,
                    None,
                    Mode::Restore {
                        agent_id: Some(id.clone())
                    }
                ),
                Outcome::Unavailable {
                    reason: BridgeReceiverUnavailable::NoEligibleAgent
                }
            );
            let call = ToolCallId::new(format!("register-{id}"));
            h.tool_routing
                .tool_runtime
                .tool_agents
                .insert(call.clone(), id.clone());
            h.tool_routing
                .tool_runtime
                .pending_tool_providers
                .insert(call.clone(), crate::test_connection_id("bridge"));
            assert!(matches!(
                resolve(&mut h, None, Mode::Register { tool_call_id: call }),
                Outcome::Error {
                    kind: tau_proto::BridgeReceiverErrorKind::InvalidCaller,
                    ..
                }
            ));
        }
        assert_tool_access(&mut h, &spec, &main, true);
        h.shutdown().expect("shutdown");
        (main, ordinary, child, bootstrap)
    };
    let mut h =
        quiet_provider_harness_with_start_reason(&state, tau_proto::SessionStartReason::Resume)
            .expect("resume");
    let spec = register_restricted_tool(&mut h);
    assert_eq!(h.main_agent_id(), Some(&main));
    for id in [&ordinary, &child, &bootstrap] {
        // A child may no longer be loaded after shutdown; no identity
        // substitution is permitted either way.
        assert!(!h.tool_identity_is_authorized(&spec.name, Some(id)));
        assert_eq!(
            resolve(
                &mut h,
                None,
                Mode::Restore {
                    agent_id: Some(id.clone())
                }
            ),
            Outcome::Unavailable {
                reason: BridgeReceiverUnavailable::NoEligibleAgent
            }
        );
    }
    assert_tool_access(&mut h, &spec, &main, true);
    assert_eq!(
        resolve(
            &mut h,
            Some("engineer"),
            Mode::Restore {
                agent_id: Some(main.clone())
            }
        ),
        Outcome::Selected {
            agent_id: main.clone()
        }
    );
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&main)
        .expect("main")
        .dispatch
        .terminating = true;
    assert_tool_access(&mut h, &spec, &main, false);
    h.shutdown().expect("shutdown");
}

/// Main receiver creation remains lazy and prompt-free, preserves role
/// constraints, rejects stale manual designations, and never replaces an
/// unavailable bound main.
#[test]
fn canonical_main_receiver_lazy_ensure_and_fail_closed_selection() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    connect_ready_message_publisher(&mut h, "bridge", "test-bridge");
    let ordinary = h.create_durable_user_agent("s1".parse().expect("session"), "engineer");
    let absent = Outcome::Unavailable {
        reason: BridgeReceiverUnavailable::NoEligibleAgent,
    };
    assert_eq!(
        resolve(
            &mut h,
            None,
            Mode::Ensure {
                preferred_agent_id: None
            }
        ),
        absent
    );
    configure_main_role(&mut h, "engineer");
    assert_eq!(
        resolve(
            &mut h,
            None,
            Mode::Select {
                preferred_agent_id: Some(ordinary.clone())
            }
        ),
        absent
    );
    assert_eq!(
        resolve(
            &mut h,
            Some("engineer-junior"),
            Mode::Ensure {
                preferred_agent_id: None
            }
        ),
        absent
    );
    assert!(h.main_agent_id().is_none());
    let Outcome::Selected { agent_id: main } = resolve(
        &mut h,
        None,
        Mode::Ensure {
            preferred_agent_id: Some(ordinary.clone()),
        },
    ) else {
        panic!("main creation");
    };
    assert_eq!(h.main_agent_id(), Some(&main));
    assert_ne!(main, ordinary);
    assert_eq!(
        resolve(
            &mut h,
            None,
            Mode::Restore {
                agent_id: Some(ordinary.clone())
            }
        ),
        absent
    );
    assert_eq!(
        resolve(
            &mut h,
            None,
            Mode::Select {
                preferred_agent_id: Some(ordinary)
            }
        ),
        Outcome::Selected {
            agent_id: main.clone()
        }
    );
    assert_eq!(
        resolve(
            &mut h,
            Some("engineer-junior"),
            Mode::Select {
                preferred_agent_id: None
            }
        ),
        absent
    );
    let call = ToolCallId::new("register-main");
    h.tool_routing
        .tool_runtime
        .tool_agents
        .insert(call.clone(), main.clone());
    h.tool_routing
        .tool_runtime
        .pending_tool_providers
        .insert(call.clone(), crate::test_connection_id("bridge"));
    assert_eq!(
        resolve(&mut h, None, Mode::Register { tool_call_id: call }),
        Outcome::Selected {
            agent_id: main.clone()
        }
    );
    let events = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(main.as_str())
        .expect("events");
    assert!(events.iter().all(|record| !matches!(
        record.event,
        Event::AgentPromptSubmitted(_) | Event::AgentPromptStarted(_)
    )));
    h.handle_extension_event_inner(
        &crate::test_connection_id("bridge"),
        Event::MessageDeliveredReported(tau_proto::MessageDelivered::new(
            tau_proto::RawMessagePublisherId::new("test-bridge"),
            tau_proto::MessageAgentTarget::new(main.as_str()),
            tau_proto::MessageFactId::new("main-dm"),
            tau_proto::MessageParty {
                stable_id: "allowed-user".to_owned(),
                display_name: None,
                sender_auth: None,
                sender_trust: None,
            },
            None,
            "admitted DM",
        )),
    )
    .expect("deliver to selected main");
    assert_eq!(
        super::dispatch::event_log_count(&h, |event| matches!(
            event, Event::MessageDelivered(message)
                if message.agent_id.as_str() == main.as_str() && message.message_id.as_str() == "main-dm"
        )),
        1
    );
    let count = h.agent_runtime.agent_registry.agents.len();
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&main)
        .expect("main")
        .dispatch
        .terminating = true;
    for mode in [
        Mode::Restore {
            agent_id: Some(main.clone()),
        },
        Mode::Select {
            preferred_agent_id: None,
        },
        Mode::Ensure {
            preferred_agent_id: None,
        },
    ] {
        assert_eq!(resolve(&mut h, None, mode), absent);
    }
    assert_eq!(h.main_agent_id(), Some(&main));
    assert_eq!(h.agent_runtime.agent_registry.agents.len(), count);
    h.shutdown().expect("shutdown");
}

/// Required-tools declarations validate the final instance surface, not a grant
/// inherited from a shared role; unscoped tools retain ordinary availability.
#[test]
fn canonical_main_required_tools_cannot_restore_withheld_authority() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    configure_main_role(&mut h, "engineer");
    let spec = register_restricted_tool(&mut h);
    let ordinary = h.create_durable_user_agent("s1".parse().expect("session"), "engineer");
    h.config
        .available_roles
        .get_mut("engineer")
        .expect("role")
        .required_tools = vec![ToolName::new("bot_dm")];
    let main = h.ensure_main_agent().expect("ensure").expect("main");
    let model = h.config.selected_model.clone().expect("model");
    assert!(h.validate_required_tools_for_role("engineer").is_ok());
    assert!(matches!(
        h.prepare_tool_surface_for_dispatch("engineer", &ordinary, &model),
        Err(super::super::prompt_materialization::PromptSurfaceError::RequiredToolsUnavailable(message))
            if message.contains("bot_dm")
    ));
    assert!(
        h.prepare_tool_surface_for_dispatch("engineer", &main, &model)
            .is_ok()
    );
    assert!(!h.tool_identity_is_authorized(&spec.name, None));
    assert!(h.tool_identity_is_authorized(&ToolName::new("other_zulip_send"), Some(&ordinary)));
    h.shutdown().expect("shutdown");
}

/// Give main a separate provider of a required tool, so its eligibility can
/// change without disconnecting either the model or the terminal interceptor.
fn trailer_main(h: &mut Harness, restricted: Option<&str>) -> AgentId {
    h.install_internal_tool_handlers(vec![Arc::new(super::dispatch::RejectingStatusTool)]);
    let role = h.config.available_roles.get_mut("engineer").expect("role");
    role.required_tools = vec![ToolName::new("trailer_required")];
    role.enable_tools.push(ToolName::new("request_attention"));
    configure_main_role(h, "engineer");
    if let Some(name) = restricted {
        h.config.tool_policy.canonical_main_only = vec![ToolName::new(name)];
    }
    connect_trailer_required_tool(h, "trailer-tool");
    let main = h.ensure_main_agent().expect("ensure main").expect("main");
    assert!(h.main_agent_is_eligible(&main));
    main
}

fn connect_trailer_required_tool(h: &mut Harness, provider: &str) {
    connect_ready_configured_extension(h, provider, provider, tau_proto::ClientKind::Tool);
    h.tool_routing.registry.register(
        &crate::test_connection_id(provider),
        super::dispatch::shared_test_tool_spec("trailer_required"),
    );
}

fn intercept_trailer_terminal(h: &mut Harness) -> Arc<Mutex<Vec<RoutedFrame>>> {
    let frames = connect_test_tool(h, "trailer-interceptor");
    h.handle_extension_event(
        "trailer-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::PROVIDER_RESPONSE_FINISHED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept provider terminals");
    frames
}

fn release_trailer_terminal(h: &mut Harness) {
    h.handle_extension_event(
        "trailer-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release parked terminal");
}

fn read_trailer_terminal(h: &Harness, id: &tau_proto::AgentPromptId) -> ProviderResponseFinished {
    let terminals = event_log_events(h)
        .into_iter()
        .filter_map(|event| match event {
            Event::ProviderResponseFinished(response) if &response.agent_prompt_id == id => {
                Some(response)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    let [terminal] = <[_; 1]>::try_from(terminals).expect("exactly one canonical terminal");
    terminal
}

fn assert_live_provider_history(h: &Harness, index: usize, original: &[ContextItem]) {
    let prompt = read_nth_prompt_created(h, index);
    let actual = prompt.context.flatten_iter()
        .filter(|item| matches!(item, ContextItem::Message(message) if message.role == tau_proto::ContextRole::Assistant))
        .collect::<Vec<_>>();
    assert!(actual.starts_with(original), "exact prefix: {actual:?}");
}

fn done_only_trailer_compaction(h: &mut Harness) {
    super::dispatch::enable_remote_compaction_for_test_model(h);
    h.provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("model")
        .supports_standalone_compaction = true;
    h.config
        .available_roles
        .get_mut("engineer")
        .expect("role")
        .compactions
        .insert(
            "finished".to_owned(),
            tau_config::settings::CompactionPolicy {
                threshold: path_tau_config_settings::CompactionPolicyThreshold::Tokens(100),
                enable: true,
                when: tau_config::settings::ContextPolicyWhen {
                    idle: None,
                    at: path_tau_config_settings::ContextPolicyPoint::OuterTurnFinished,
                    statuses: Some(vec![tau_proto::AgentWorkStatusPhase::Done]),
                },
            },
        );
}

/// A live veto changes transcript presentation but not provider history.
/// A capacity-rejected attempt never permanently revokes a frozen grant.
#[test]
fn parked_attention_trailer_rechecks_main_at_each_admission() {
    use super::dispatch::{event_log_count, provider_text_response};
    use crate::harness::assistant_text_from_output_items;

    for (full, reconnect, restricted, cancel) in [
        (false, false, true, false),
        (true, false, true, false),
        (true, true, true, false),
        (false, false, false, false),
        (false, false, true, true),
    ] {
        let td = TempDir::new().expect("tempdir");
        let state = td.path().join("state");
        let mut h = quiet_provider_harness(&state).expect("harness");
        let main = trailer_main(&mut h, restricted.then_some("request_attention"));
        let live = connect_test_tool(&mut h, "trailer-observer");
        let observer = crate::test_connection_id("trailer-observer");
        h.runtime_io
            .bus
            .set_protocol_version(&observer, tau_proto::PROTOCOL_VERSION);
        h.complete_subscription(
            &observer,
            vec![],
            vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_ATTENTION_REQUESTED,
            )],
        )
        .expect("subscribe to live attention");
        let _interceptor = intercept_trailer_terminal(&mut h);
        h.dispatch_prompt_for_agent(&main, PendingPrompt::user("finish".into()))
            .expect("dispatch");
        let prompt = read_nth_prompt_created(&h, 0);
        let raw = "Résumé.\ntau-status: done - Ready\ntau-request-attention: Approve release?";
        let response =
            provider_text_response(&prompt.agent_prompt_id, prompt.agent_id.clone(), raw);
        let original = response.output_items.clone();
        h.handle_provider_response_finished(response)
            .expect("park terminal");
        assert!(h.runtime_io.publication.pending_intercept.is_some());
        assert_eq!(
            event_log_count(&h, |event| matches!(
                event,
                Event::ProviderResponseFinished(_)
            )),
            0
        );
        h.handle_disconnect(&crate::test_connection_id("trailer-tool"));
        assert!(!h.main_agent_is_eligible(&main));
        if !restricted {
            h.config
                .available_roles
                .get_mut("engineer")
                .expect("role")
                .enable_tools
                .retain(|tool| tool.as_str() != "request_attention");
        }
        if cancel {
            h.handle_cancel_prompt(
                crate::harness::harness_connection_id(),
                &tau_proto::UiCancelPrompt {
                    session_id: h.session_runtime.current_session_id.clone(),
                    target_agent_id: Some(prompt.agent_id.clone()),
                    agent_prompt_id: Some(prompt.agent_prompt_id.clone()),
                },
            );
        }
        if full {
            reject_next_semantic_admission(&h);
        }
        release_trailer_terminal(&mut h);
        if full {
            assert_eq!(
                event_log_count(&h, |event| matches!(
                    event,
                    Event::ProviderResponseFinished(_)
                )),
                0
            );
            assert_eq!(
                h.agent_runtime.agent_registry.agents[&main]
                    .turn
                    .work_status
                    .phase(),
                tau_proto::AgentWorkStatusPhase::Unreported
            );
            if reconnect {
                connect_trailer_required_tool(&mut h, "trailer-tool-again");
                assert!(h.main_agent_is_eligible(&main));
            }
            h.retry_pending_agent_publish_completion(&main);
            h.retry_pending_agent_publish_completion(&main);
        }
        let terminal = read_trailer_terminal(&h, &prompt.agent_prompt_id);
        let permitted = !cancel && (!restricted || reconnect);
        assert_eq!(
            live.lock()
                .expect("observer frames")
                .iter()
                .filter(|frame| matches!(
                    peel_inner_event(&frame.frame), Some(Event::AgentAttentionRequested(request))
                        if request.reason == "Approve release?"
                ))
                .count(),
            usize::from(permitted),
        );
        if cancel {
            assert_eq!(terminal.error.as_deref(), Some("cancelled"));
            assert!(terminal.output_items.is_empty());
            assert!(terminal.accepted_trailer_text.is_empty());
            assert_eq!(
                h.agent_runtime.agent_registry.agents[&main]
                    .turn
                    .work_status
                    .phase(),
                tau_proto::AgentWorkStatusPhase::Unreported
            );
        } else {
            assert_eq!(
                h.agent_runtime.agent_registry.agents[&main]
                    .turn
                    .work_status
                    .phase(),
                tau_proto::AgentWorkStatusPhase::Done
            );
            assert_eq!(
                assistant_text_from_output_items(&terminal.output_items).as_deref(),
                Some(if permitted {
                    "Résumé."
                } else {
                    "Résumé.\ntau-request-attention: Approve release?"
                })
            );
            assert_eq!(
                tau_proto::response_trailer::provider_output(
                    &terminal.output_items,
                    &terminal.accepted_trailer_text
                ),
                original,
            );
        }

        // Verify the model sees the same typed assistant message on each
        // side of a real journal restart, not just after direct reconstruction.
        if restricted && !full && !cancel {
            let name = ToolName::new("request_attention");
            let spec = h
                .tool_routing
                .registry
                .resolve_provider(&name)
                .expect("internal attention is registered")
                .tool
                .clone();
            let call = ToolCallId::new("stale-attention-call");
            h.prompt_coordination
                .prompt_runtime
                .tool_specs
                .insert(prompt.agent_prompt_id.clone(), vec![spec]);
            h.prompt_coordination
                .prompt_runtime
                .record_tool_call_prompt(call.clone(), prompt.agent_prompt_id.clone());
            h.execute_agent_tool_call(
                &main,
                &AgentToolCall {
                    call_ref: None,
                    id: call.clone(),
                    name,
                    tool_type: tau_proto::ToolType::Function,
                    arguments: CborValue::Map(vec![(
                        CborValue::Text("reason".into()),
                        CborValue::Text("Approve release?".into()),
                    )]),
                },
            )
            .expect("reject the same control through its direct tool route");
            assert_eq!(
                event_log_count(&h, |event| matches!(
                    event, Event::ProviderToolError(error) if error.call_id == call
                        && error.message.contains("restricted to the available canonical session main")
                )),
                1
            );
            connect_trailer_required_tool(&mut h, "trailer-tool-again");
            h.dispatch_prompt_for_agent(&main, PendingPrompt::user("live follow-up".into()))
                .expect("continue");
            assert_live_provider_history(&h, 1, &original);
            let follow_up = read_nth_prompt_created(&h, 1);
            h.handle_provider_response_finished(provider_text_response(
                &follow_up.agent_prompt_id,
                follow_up.agent_id,
                "",
            ))
            .expect("park follow-up");
            release_trailer_terminal(&mut h);
            h.shutdown().expect("shutdown");
            drop(h);
            wait_for_session_unlock(&state, "s1");
            let mut resumed = quiet_provider_harness_with_start_reason(
                &state,
                tau_proto::SessionStartReason::Resume,
            )
            .expect("cold replay");
            resumed
                .dispatch_prompt_for_agent(&main, PendingPrompt::user("cold follow-up".into()))
                .expect("continue after replay");
            assert_live_provider_history(&resumed, 0, &original);
            resumed.shutdown().expect("shutdown");
        } else {
            h.shutdown().expect("shutdown");
        }
    }
}

/// Restoring a status line as prose must also restore the final-status and
/// eager-compaction policy that would have applied without that report.
#[test]
fn parked_status_trailer_veto_matches_arrival_veto() {
    use tau_proto::{AgentWorkStatusPhase as Phase, FinalStatusDisposition as Disposition};

    use super::dispatch::{event_log_count, provider_text_response};

    for (prior_working, unanswered, reported, done_policy, expected_status, disposition) in [
        (
            false,
            false,
            "working",
            false,
            Phase::Unreported,
            Disposition::Accepted,
        ),
        (
            true,
            false,
            "done",
            false,
            Phase::Working,
            Disposition::Challenged,
        ),
        (
            true,
            true,
            "done",
            false,
            Phase::Unknown,
            Disposition::Accepted,
        ),
        (
            false,
            false,
            "done",
            true,
            Phase::Unreported,
            Disposition::Accepted,
        ),
    ] {
        for early_veto in [true, false] {
            let tmp = TempDir::new().expect("tempdir");
            let mut h = quiet_provider_harness(tmp.path()).expect("harness");
            let main = trailer_main(&mut h, Some("status"));
            if done_policy {
                done_only_trailer_compaction(&mut h);
            }
            if prior_working {
                h.report_agent_work_status(
                    &main,
                    crate::WorkStatusReport::new(Phase::Working, "Started".into()).expect("report"),
                )
                .expect("working");
            }
            let interceptor = intercept_trailer_terminal(&mut h);
            h.dispatch_prompt_for_agent(&main, PendingPrompt::user("finish".into()))
                .expect("dispatch");
            let prompt = read_nth_prompt_created(&h, 0);
            if unanswered {
                h.agent_runtime
                    .agent_registry
                    .agents
                    .get_mut(&main)
                    .expect("main")
                    .turn
                    .work_status
                    .record_reminder_delivery();
            }
            let mut response = provider_text_response(
                &prompt.agent_prompt_id,
                prompt.agent_id.clone(),
                &format!("Result.\ntau-status: {reported} - Ready"),
            );
            response.usage = Some(tau_proto::ProviderTokenUsage {
                prompt_sent_tokens: 250,
                ..Default::default()
            });
            let original = response.output_items.clone();
            let disconnect = |h: &mut Harness| {
                h.handle_disconnect(&crate::test_connection_id("trailer-tool"));
                assert!(!h.main_agent_is_eligible(&main));
            };
            let cursor = h.agent_runtime.agent_registry.agents[&main]
                .dispatch
                .next_prompt_index;
            if early_veto {
                disconnect(&mut h);
            }
            h.handle_provider_response_finished(response)
                .expect("park terminal");
            assert!(h.runtime_io.publication.pending_intercept.is_some());
            let Event::ProviderResponseFinished(parked) = intercepted_payload(&interceptor).0
            else {
                panic!("expected parked terminal");
            };
            assert_eq!(
                parked.automatic_compaction_decision.is_some(),
                done_policy && !early_veto
            );
            assert_eq!(
                h.agent_runtime.agent_registry.agents[&main]
                    .dispatch
                    .next_prompt_index,
                cursor
            );
            if !early_veto {
                disconnect(&mut h);
            }
            release_trailer_terminal(&mut h);
            let terminal = read_trailer_terminal(&h, &prompt.agent_prompt_id);
            assert_eq!(terminal.final_status_disposition, disposition);
            assert_eq!(terminal.output_items, original);
            assert!(terminal.accepted_trailer_text.is_empty());
            assert!(terminal.automatic_compaction_decision.is_none());
            assert_eq!(
                h.agent_runtime.agent_registry.agents[&main]
                    .turn
                    .work_status
                    .phase(),
                expected_status
            );
            assert_eq!(
                event_log_count(&h, |event| matches!(
                    event, Event::AgentPromptSteered(steer) if steer.text == crate::harness::WORKING_FINAL_STATUS_REMINDER
                )),
                usize::from(disposition == Disposition::Challenged)
            );
            if done_policy {
                assert_eq!(
                    h.agent_runtime.agent_registry.agents[&main]
                        .dispatch
                        .next_prompt_index,
                    cursor
                );
                let records = h
                    .session_runtime
                    .agent_store
                    .snapshot_agent_events_for_test(prompt.agent_id.as_str())
                    .expect("durable records");
                let cold = tau_core::AgentTree::try_from_events(prompt.agent_id, &records)
                    .expect("cold replay");
                assert!(cold.standalone_compaction_recovery().is_none());
            }
            h.shutdown().expect("shutdown");
        }
    }
}

/// A status-dependent eager decision remains provisional across Full, and
/// cancellation cannot carry the success policy into the canceled terminal.
#[test]
fn parked_status_eager_decision_commits_only_for_admitted_success() {
    use tau_proto::AgentWorkStatusPhase as Phase;

    use super::dispatch::{event_log_count, provider_text_response, provider_tool_response};

    for canceled in [false, true] {
        let tmp = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(tmp.path()).expect("harness");
        enable_test_role_tools(&mut h, &["self_info"]);
        let main = trailer_main(&mut h, Some("status"));
        done_only_trailer_compaction(&mut h);
        h.dispatch_prompt_for_agent(&main, PendingPrompt::user("finish".into()))
            .expect("dispatch");
        let initial = read_nth_prompt_created(&h, 0);
        h.handle_provider_response_finished(provider_tool_response(
            &initial,
            "trailer-eager-tool",
            "self_info",
            CborValue::Map(Vec::new()),
        ))
        .expect("complete tool round");
        let prompt = read_nth_prompt_created(&h, 1);
        let interceptor = intercept_trailer_terminal(&mut h);
        let mut response = provider_text_response(
            &prompt.agent_prompt_id,
            prompt.agent_id.clone(),
            "Result.\ntau-status: done - Ready",
        );
        response.usage = Some(tau_proto::ProviderTokenUsage {
            prompt_sent_tokens: 250,
            ..Default::default()
        });
        let cursor = h.agent_runtime.agent_registry.agents[&main]
            .dispatch
            .next_prompt_index;
        h.handle_provider_response_finished(response)
            .expect("park success");
        let Event::ProviderResponseFinished(parked) = intercepted_payload(&interceptor).0 else {
            panic!("expected parked terminal");
        };
        assert!(parked.automatic_compaction_decision.is_some());
        reject_next_semantic_admission(&h);
        release_trailer_terminal(&mut h);
        assert_eq!(
            h.agent_runtime.agent_registry.agents[&main]
                .dispatch
                .next_prompt_index,
            cursor
        );
        if canceled {
            h.handle_cancel_prompt(
                crate::harness::harness_connection_id(),
                &tau_proto::UiCancelPrompt {
                    session_id: h.session_runtime.current_session_id.clone(),
                    target_agent_id: Some(prompt.agent_id.clone()),
                    agent_prompt_id: Some(prompt.agent_prompt_id.clone()),
                },
            );
        }
        h.retry_pending_agent_publish_completion(&main);
        h.retry_pending_agent_publish_completion(&main);
        let terminal = read_trailer_terminal(&h, &prompt.agent_prompt_id);
        assert_eq!(
            terminal.automatic_compaction_decision,
            if canceled {
                None
            } else {
                parked.automatic_compaction_decision
            },
        );
        assert_eq!(terminal.error.as_deref(), canceled.then_some("cancelled"));
        assert_eq!(
            h.agent_runtime.agent_registry.agents[&main]
                .turn
                .work_status
                .phase(),
            if canceled {
                Phase::Unreported
            } else {
                Phase::Done
            },
        );
        assert_eq!(
            event_log_count(&h, |event| matches!(
                event,
                Event::AgentOuterTurnFinished(_)
            )),
            1
        );
        assert_eq!(
            event_log_count(&h, |event| matches!(
                event,
                Event::AgentStandaloneCompactionStarted(_)
            )),
            usize::from(!canceled)
        );
        assert!(
            h.prompt_coordination
                .prompt_runtime
                .pending_publish_completions
                .is_empty()
        );
        h.shutdown().expect("shutdown");
    }
}

/// Keeping some controls as prose splits the original omission run. An
/// oversized split must not prevent the fitting authorized terminal.
#[test]
fn trailer_wire_limit_applies_to_the_selected_interpretation() {
    use tau_proto::{AgentWorkStatusPhase as Phase, ProviderFailureKind};

    use super::dispatch::provider_text_response;

    let trailers = "\ntau-status: done - Finished\ntau-request-attention: Approve?".repeat(96);
    let mut text =
        "x".repeat(tau_proto::MAX_SEMANTIC_MESSAGE_BYTES as usize - trailers.len() - 1024);
    text.push_str(&trailers);
    for revoked in [false, true] {
        let tmp = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(tmp.path()).expect("harness");
        let main = trailer_main(&mut h, Some("request_attention"));
        let intercepted = intercept_trailer_terminal(&mut h);
        h.dispatch_prompt_for_agent(&main, PendingPrompt::user("finish".into()))
            .expect("dispatch");
        let prompt = read_nth_prompt_created(&h, 0);
        let mut response = provider_text_response(&prompt.agent_prompt_id, prompt.agent_id, &text);
        response.usage = Some(tau_proto::ProviderTokenUsage {
            prompt_sent_tokens: 250,
            response_received_tokens: 20,
            ..Default::default()
        });
        h.handle_provider_response_finished(response)
            .expect("park fitting terminal");
        let Event::ProviderResponseFinished(parked) = intercepted_payload(&intercepted).0 else {
            panic!("expected parked terminal");
        };
        assert!(parked.failure_kind.is_none());
        assert_eq!(parked.accepted_trailer_text.len(), 1);
        if revoked {
            h.handle_disconnect(&crate::test_connection_id("trailer-tool"));
            assert!(!h.main_agent_is_eligible(&main));
        }
        release_trailer_terminal(&mut h);
        let terminal = read_trailer_terminal(&h, &prompt.agent_prompt_id);
        assert_eq!(
            terminal.failure_kind,
            revoked.then_some(ProviderFailureKind::OutputTooLarge)
        );
        assert_eq!(terminal.usage, parked.usage);
        assert_eq!(terminal.output_items.is_empty(), revoked);
        assert_eq!(terminal.accepted_trailer_text.len(), usize::from(!revoked));
        assert_eq!(
            h.agent_runtime.agent_registry.agents[&main]
                .turn
                .work_status
                .phase(),
            if revoked {
                Phase::Unreported
            } else {
                Phase::Done
            }
        );
        h.shutdown().expect("shutdown");
    }
}
