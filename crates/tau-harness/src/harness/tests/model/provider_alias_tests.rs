//! Context-boundary account selection through accepted quota and transcript
//! events.

use std::time::SystemTime;

use tau_config::provider_usage_hint::ProviderUsageHint;
use tau_config::settings::Codemode;

use super::super::dispatch::TestAgentStartBuiltin;
use super::*;
use crate::harness::{PendingRenderedPreview, PendingRenderedPrompt};

/// Installs the same configured alias and concrete routes in live and cold
/// harnesses.
fn configure_alias(h: &mut Harness, config_dir: &Path) {
    configure_alias_with_hints(h, config_dir, None);
}

/// Loads optional recorded usage through the production startup config path.
fn configure_alias_with_hints(h: &mut Harness, config_dir: &Path, state_dir: Option<&Path>) {
    std::fs::create_dir_all(config_dir).expect("config directory");
    std::fs::write(
        config_dir.join("harness.yaml"),
        "aliases:\n  providers:\n    current: [first, second]\n    trio: [current, third]\nagents:\n  model: current/model\n",
    )
    .expect("alias config");
    let settings =
        path_tau_config_settings::load_harness_settings_in(&path_tau_config_settings::TauDirs {
            config_dir: Some(config_dir.to_owned()),
            state_dir: state_dir.map(Path::to_owned),
        })
        .expect("load alias");
    h.config.accepted_harness_settings.provider_aliases = settings.provider_aliases;
    h.config
        .available_roles
        .get_mut(&h.config.selected_role)
        .expect("role")
        .model = Some("current/model".into());
    connect_provider_source(h, "alias-owner");
    h.set_provider_models(
        &crate::test_connection_id("alias-owner"),
        vec![
            provider_model("first/model".into(), 128_000),
            provider_model("second/model".into(), 128_000),
        ],
    );
}

/// Builds a fresh account constraint shared by live reports and recorded hints.
fn quota_window(used: u16) -> tau_proto::ProviderQuotaWindow {
    let now = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_millis() as u64;
    serde_json::from_value(serde_json::json!({
        "key": {"limit_id": "account", "window_id": "primary"},
        "used_basis_points": used,
        "usage_observed_at_unix_ms": now,
        "window_seconds": 18000
    }))
    .expect("quota window")
}

/// Reports fresh account quota through the normal validated owner path.
fn quota(h: &mut Harness, provider: &str, sequence: u64, used: u16) {
    h.handle_provider_quota_replace(
        &crate::test_connection_id("alias-owner"),
        tau_proto::ProviderQuotaReplace {
            provider: tau_proto::ProviderName::new(provider),
            profile_epoch: tau_proto::ProviderQuotaEpoch::parse("alias-test").expect("epoch"),
            sequence: tau_proto::ProviderQuotaSequence::new(sequence),
            establishes_new_epoch: sequence == 1,
            windows: vec![quota_window(used)],
            route_bindings: Vec::new(),
        },
    );
    assert!(
        h.current_provider_quota(&tau_proto::ProviderName::new(provider))
            .is_some()
    );
}

/// Announces capability or a later empty state through the validated provider
/// path.
fn empty_quota(h: &mut Harness, provider: &str, epoch: &str, sequence: u64, new_epoch: bool) {
    h.handle_provider_quota_replace(
        &crate::test_connection_id("alias-owner"),
        tau_proto::ProviderQuotaReplace {
            provider: tau_proto::ProviderName::new(provider),
            profile_epoch: tau_proto::ProviderQuotaEpoch::parse(epoch).expect("epoch"),
            sequence: tau_proto::ProviderQuotaSequence::new(sequence),
            establishes_new_epoch: new_epoch,
            windows: Vec::new(),
            route_bindings: Vec::new(),
        },
    );
}

/// Records unequal advisory headroom before loading aliases, as on real
/// startup.
fn configure_recorded_alias(h: &mut Harness, root: &Path) {
    let state = root.join("hints");
    for (provider, used) in [("first", 9000), ("second", 1000)] {
        ProviderUsageHint::from_windows(
            tau_proto::ProviderName::new(provider),
            &[quota_window(used)],
        )
        .expect("nonempty hint")
        .write(&state)
        .expect("record hint");
    }
    configure_alias_with_hints(h, &root.join("config"), Some(&state));
}

/// Empty startup announcements must not hide recorded headroom; live changes
/// affect new contexts but cannot move the context already selected from hints.
#[test]
fn provider_alias_initial_empty_quota_uses_recorded_hints_and_pins_context() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("harness");
    configure_recorded_alias(&mut h, td.path());
    for provider in ["first", "second"] {
        empty_quota(&mut h, provider, "alias-test", 1, true);
    }
    assert_eq!(
        h.resolve_context_model(&"current/model".into()),
        ModelId::from("second/model")
    );
    // A known low-headroom candidate makes this regression decisive:
    // suppressing the other candidate's startup hint would always select
    // the wrong provider.
    quota(&mut h, "first", 2, 9000);
    let cid = ensure_test_user_agent(&mut h);
    assert_eq!(selected(&h, &cid), ModelId::from("second/model"));
    quota(&mut h, "first", 3, 0);
    quota(&mut h, "second", 2, 9500);
    assert_eq!(selected(&h, &cid), ModelId::from("second/model"));
    assert_eq!(
        h.resolve_context_model(&"current/model".into()),
        ModelId::from("first/model")
    );
}

/// Live unknown state after an observation, clear, or profile replacement must
/// not resurrect the old account's recorded high-headroom hint.
#[test]
fn provider_alias_live_unknown_does_not_reuse_startup_hint() {
    for transition in ["empty", "clear", "profile", "expired"] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path().join("state")).expect("harness");
        configure_recorded_alias(&mut h, td.path());
        quota(&mut h, "first", 1, 9000);
        quota(&mut h, "second", 1, 1000);
        match transition {
            "empty" => empty_quota(&mut h, "second", "alias-test", 2, false),
            "profile" => empty_quota(&mut h, "second", "new-profile", 1, true),
            "clear" => h.handle_provider_quota_clear(
                &crate::test_connection_id("alias-owner"),
                tau_proto::ProviderQuotaClear {
                    provider: tau_proto::ProviderName::new("second"),
                    profile_epoch: tau_proto::ProviderQuotaEpoch::parse("alias-test")
                        .expect("epoch"),
                    sequence: tau_proto::ProviderQuotaSequence::new(2),
                },
            ),
            "expired" => {
                let mut window = quota_window(0);
                window.usage_observed_at_unix_ms =
                    serde_json::from_value(serde_json::json!(1)).expect("old timestamp");
                h.handle_provider_quota_replace(
                    &crate::test_connection_id("alias-owner"),
                    tau_proto::ProviderQuotaReplace {
                        provider: tau_proto::ProviderName::new("second"),
                        profile_epoch: tau_proto::ProviderQuotaEpoch::parse("alias-test")
                            .expect("epoch"),
                        sequence: tau_proto::ProviderQuotaSequence::new(2),
                        establishes_new_epoch: false,
                        windows: vec![window],
                        route_bindings: Vec::new(),
                    },
                );
            }
            _ => unreachable!(),
        }
        assert_eq!(
            h.resolve_context_model(&"current/model".into()),
            ModelId::from("first/model"),
            "{transition}"
        );
    }
}

#[test]
fn concrete_default_is_not_an_alias_reference() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("harness");
    configure_recorded_alias(&mut h, td.path());
    let alias = ModelId::from("current/model");
    let mut high = provider_model(alias.clone(), 128_000);
    high.default_affinity = 100;
    let mut models = provider_models([high]);
    let mut roles = path_std_collections::HashMap::from([(
        "worker".to_owned(),
        path_tau_config_settings::AgentRole::default(),
    )]);
    let aliases = &h.config.accepted_harness_settings.provider_aliases;
    for advertised in [false, true] {
        let target = ModelId::from("second/model");
        if advertised {
            let mut low = provider_model(target.clone(), 128_000);
            low.default_affinity = 1;
            models.insert(target.clone(), low);
        }
        roles.get_mut("worker").expect("role").model = None;
        assert_eq!(
            select_model_for_role(aliases, &models, &roles, "worker"),
            Some(alias.clone())
        );
        roles.get_mut("worker").expect("role").model = Some(alias.clone());
        assert_eq!(
            select_model_for_role(aliases, &models, &roles, "worker"),
            advertised.then_some(target)
        );
    }
}

#[test]
fn delegate_catalog_follows_live_alias_without_pinning() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("harness");
    configure_recorded_alias(&mut h, td.path());
    h.install_internal_tool_handlers(vec![std::sync::Arc::new(
        super::super::dispatch::TestAgentStartBuiltin,
    )]);
    enable_test_role_tools(&mut h, &["agent_start"]);
    h.config.accepted_harness_settings.startup.codemode = Codemode::Disabled.into();
    let agent = ensure_test_user_agent(&mut h);
    h.config.available_roles.insert(
        "live-worker".into(),
        path_tau_config_settings::AgentRole {
            model: Some("trio/worker".into()),
            ..Default::default()
        },
    );
    h.set_provider_models(
        &crate::test_connection_id("alias-owner"),
        vec![
            provider_model("first/model".into(), 128_000),
            provider_model("first/worker".into(), 128_000),
            provider_model("third/worker".into(), 128_000),
            provider_model("second/model".into(), 128_000),
        ],
    );
    let start = crate::InternalToolHandler::tool_specs(&TestAgentStartBuiltin).remove(0);
    let check = |h: &Harness, expected| {
        let tools = h.tool_definitions_from_specs(Default::default(), std::slice::from_ref(&start));
        let description = tools[0].description.as_ref().expect("agent_start");
        assert_eq!(description.contains("live-worker"), expected);
        let prompt = h
            .try_build_system_prompt_for_role_and_agent(
                &h.config.selected_role,
                Some(&agent),
                Some(&agent),
                std::slice::from_ref(&start),
                Some(&ModelId::from("second/model")),
                false,
            )
            .expect("render catalog");
        assert!(prompt.contains("## Available agent roles"));
        assert_eq!(prompt.contains("live-worker"), expected);
        if expected {
            assert!(prompt.contains("first/worker"));
        }
    };
    check(&h, false);
    quota(&mut h, "first", 1, 0);
    check(&h, true);
    h.dispatch_prompt_for_agent(&agent, PendingPrompt::user("check".into()))
        .expect("dispatch");
    let mut prompt = read_nth_prompt_created(&h, 0);
    let mut render = h
        .prepare_prompt_surface_for_preview(&h.config.selected_role, &agent, &prompt.model)
        .expect("snapshot")
        .discovery_render;
    assert!(prompt.tools.iter().any(|tool| {
        tool.name == "agent_start"
            && tool
                .description
                .as_deref()
                .is_some_and(|text| text.contains("live-worker"))
    }));
    quota(&mut h, "second", 1, 0);
    check(&h, false); // mixed tie keeps startup preview
    // A discovery-only refresh must still match the parked tool definitions.
    render.revision = render.revision.wrapping_add(1);
    prompt.system_prompt.clear();
    h.refresh_undelivered_prompt_discovery(&mut prompt, &mut render)
        .expect("refresh");
    assert!(prompt.system_prompt.contains("live-worker"));
    quota(&mut h, "first", 2, 1000);
    check(&h, false);
    h.handle_provider_quota_clear(
        &crate::test_connection_id("alias-owner"),
        tau_proto::ProviderQuotaClear {
            provider: tau_proto::ProviderName::new("second"),
            profile_epoch: tau_proto::ProviderQuotaEpoch::parse("alias-test").expect("epoch"),
            sequence: tau_proto::ProviderQuotaSequence::new(2),
        },
    );
    check(&h, true);
    // First and third now tie above the unavailable startup representative.
    quota(&mut h, "third", 1, 1000);
    check(&h, true);
}

/// Reads the concrete model that prompt materialization will use.
#[track_caller]
fn selected(h: &Harness, cid: &AgentId) -> ModelId {
    h.model_for_agent_role(&h.agent_runtime.agent_registry.agents[cid])
        .expect("available context model")
}

/// Provider-free tool inspection must still render ordinary tools and warnings,
/// without weakening inference admission or the preview's required-tool checks.
#[test]
fn provider_alias_preview_without_routes_remains_provisional() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("harness");
    enable_test_role_tools(&mut h, &["self_info"]);
    configure_alias(&mut h, &td.path().join("config"));
    h.provider_runtime.model_routes.clear();
    h.provider_runtime.model_info.clear();
    let role = h.config.selected_role.clone();
    let requester = crate::test_connection_id("alias-preview");
    let frames = connect_test_client(&mut h, requester.as_str(), tau_proto::ClientKind::Ui);

    h.send_rendered_tool_definitions_result(
        &requester,
        tau_proto::GetRenderedToolDefinitions {
            request_id: "alias-preview".to_owned(),
            role: Some(role.clone()),
        },
    );
    {
        let frames = frames.lock().expect("frames");
        let result = frames
            .iter()
            .find_map(|routed| match &routed.frame {
                HarnessOutputMessage::RenderedToolDefinitionsResult(result) => Some(result),
                _ => None,
            })
            .expect("preview result");
        assert_eq!(result.error, None);
        assert!(result.hosted_tools.is_empty());
        assert_eq!(result.warnings.len(), 1);
        assert!(result.warnings[0].contains("ordinary tool entries are provisional"));
        assert!(
            result
                .tools
                .as_ref()
                .expect("ordinary tools")
                .iter()
                .any(|tool| tool.name.as_str() == "self_info")
        );
    }
    let count = h.agent_runtime.agent_registry.agents.len();
    assert!(
        h.try_create_durable_user_agent(h.session_runtime.current_session_id.clone(), &role)
            .expect_err("real agents still require their route")
            .to_string()
            .contains("selects unavailable model")
    );
    assert_eq!(h.agent_runtime.agent_registry.agents.len(), count);
    h.config
        .available_roles
        .get_mut(&role)
        .expect("role")
        .required_tools = vec![ToolName::new("missing_preview_tool")];
    assert!(
        h.try_create_preview_agent(&role)
            .expect_err("preview still checks required tools")
            .to_string()
            .contains("missing_preview_tool")
    );
    assert_eq!(h.agent_runtime.agent_registry.agents.len(), count);
    h.shutdown().expect("shutdown");
}

/// Delayed preview rendering uses its pinned context, not the startup alias
/// representative or a fresh choice after quota changes.
#[test]
fn provider_alias_preview_uses_pinned_context_model() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("harness");
    enable_test_role_tools(&mut h, &["self_info"]);
    configure_alias(&mut h, &td.path().join("config"));
    let role = h.config.selected_role.clone();
    let advisory = h
        .config
        .accepted_harness_settings
        .provider_aliases
        .preview_model(&"current/model".into());
    let chosen: ModelId = if advisory.provider.as_str() == "first" {
        "second/model".into()
    } else {
        "first/model".into()
    };
    h.provider_runtime
        .model_info
        .get_mut(&advisory)
        .expect("advisory metadata")
        .supported_tool_types
        .clear();
    quota(&mut h, advisory.provider.as_str(), 1, 9000);
    quota(&mut h, chosen.provider.as_str(), 1, 1000);
    let cid = h.try_create_preview_agent(&role).expect("preview");
    assert_eq!(selected(&h, &cid), chosen);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    quota(&mut h, advisory.provider.as_str(), 2, 0);
    quota(&mut h, chosen.provider.as_str(), 2, 9000);
    let requester = crate::test_connection_id("pinned-alias-preview");
    let frames = connect_test_client(&mut h, requester.as_str(), tau_proto::ClientKind::Ui);
    h.prompt_coordination
        .context_discovery
        .pending_rendered_prompts
        .insert(
            agent_id.clone(),
            PendingRenderedPreview {
                requests: vec![PendingRenderedPrompt::Tools {
                    connection_id: requester,
                    request_id: "pinned-alias-preview".to_owned(),
                    role,
                }],
                deadline: Instant::now() + Duration::from_secs(30),
            },
        );
    h.complete_rendered_previews(&agent_id);
    {
        let frames = frames.lock().expect("frames");
        let result = frames
            .iter()
            .find_map(|routed| match &routed.frame {
                HarnessOutputMessage::RenderedToolDefinitionsResult(result) => Some(result),
                _ => None,
            })
            .expect("preview result");
        assert_eq!(result.error, None);
        assert!(result.warnings.is_empty());
        assert!(
            result
                .tools
                .as_ref()
                .expect("exact tools")
                .iter()
                .any(|tool| tool.name.as_str() == "self_info")
        );
    }
    h.shutdown().expect("shutdown");
}

/// Quota changes affect new agents and committed compaction successors, never
/// existing turns. Rejected boundaries cannot repick, and cold load retains the
/// existing nonpersistent routing policy rather than restoring an alias choice.
#[test]
fn provider_alias_context_stability_compaction_and_cold_load() {
    assert_context_boundary(false);
}

/// The owed inference after compaction checkpoints and dispatches the newly
/// selected destination rather than reusing the producing provider.
#[test]
fn provider_alias_compaction_continuation_uses_new_destination() {
    assert_context_boundary(true);
}

/// Startup previews are advisory: UI and queued delegation admit the one live
/// quota-selected model, including when only that model supports required tools
/// or when the old preview route disappears.
#[test]
fn provider_alias_admission_uses_selected_model_not_startup_preview() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness_memory_only(td.path()).expect("harness");
    enable_test_role_tools(&mut h, &["self_info"]);
    configure_alias(&mut h, &td.path().join("config"));
    let alias: ModelId = "current/model".into();
    let preview = h
        .config
        .accepted_harness_settings
        .provider_aliases
        .preview_model(&alias);
    let capable: ModelId = if preview.provider.as_str() == "first" {
        "second/model".into()
    } else {
        "first/model".into()
    };
    let mut incapable_info = provider_model(preview.clone(), 128_000);
    incapable_info.supported_tool_types.clear();
    h.set_provider_models(
        &crate::test_connection_id("alias-owner"),
        vec![incapable_info, provider_model(capable.clone(), 128_000)],
    );
    quota(&mut h, preview.provider.as_str(), 1, 9000);
    quota(&mut h, capable.provider.as_str(), 1, 1000);
    let role = h.config.selected_role.clone();
    h.config
        .available_roles
        .get_mut(&role)
        .expect("role")
        .required_tools = vec![ToolName::new("self_info")];
    assert!(
        h.validate_required_tools_for_role_model(&role, Some(&preview))
            .is_err()
    );
    h.validate_required_tools_for_role_model(&role, Some(&capable))
        .expect("capable model");
    h.validate_startup_required_tools()
        .expect("startup does not gate on preview");
    let source = crate::test_connection_id("alias-requester");
    let sink = connect_ready_configured_extension(
        &mut h,
        "alias-requester",
        "alias-requester",
        tau_proto::ClientKind::Action,
    );
    let admitted = h
        .prepare_new_agent_context(&role, Some(&alias))
        .expect("admit capable model");
    quota(&mut h, preview.provider.as_str(), 2, 0);
    quota(&mut h, capable.provider.as_str(), 2, 9500);
    let pinned = h
        .try_create_user_agent_with_parent(
            "s1".parse().expect("session"),
            &role,
            None,
            Vec::new(),
            tau_core::AgentPersistenceMode::Ephemeral,
            admitted,
        )
        .expect("creation keeps the admitted destination");
    assert_eq!(selected(&h, &pinned), capable);
    quota(&mut h, preview.provider.as_str(), 3, 9000);
    quota(&mut h, capable.provider.as_str(), 3, 1000);

    for (index, model_override) in [None, Some(alias.clone())].into_iter().enumerate() {
        let request_id = format!("alias-ui-{index}");
        h.handle_ui_create_agent_from(
            &source,
            tau_proto::UiCreateAgent {
                response_schema: None,
                request_id: request_id.clone(),
                literal: false,
                parent_agent: None,
                session_id: "s1".parse().expect("session"),
                role: role.clone(),
                model_override,
                effort_override: None,
                metadata: Vec::new(),
                initial_prompt: None,
                message_class: tau_proto::PromptMessageClass::User,
                originator: tau_proto::PromptOriginator::User,
                ctx_id: None,
                ephemeral: false,
            },
        )
        .expect("UI admission");
        let created = sink
            .lock()
            .expect("sink")
            .iter()
            .find_map(|frame| match peel_inner_event(&frame.frame) {
                Some(Event::UiCreateAgentResult(result)) if result.request_id == request_id => {
                    match &result.outcome {
                        tau_proto::UiCreateAgentOutcome::Created { agent_id, .. } => {
                            Some(agent_id.clone())
                        }
                        other => panic!("alias request rejected: {other:?}"),
                    }
                }
                _ => None,
            })
            .expect("created result");
        assert_eq!(selected(&h, &created), capable);
    }

    // The preview remains fixed, but losing that route cannot veto a live
    // winner.
    h.set_provider_models(
        &crate::test_connection_id("alias-owner"),
        vec![provider_model(capable.clone(), 128_000)],
    );
    quota(&mut h, capable.provider.as_str(), 4, 1000);
    let request = StartAgentRequest {
        trusted_internal_spans: Vec::new(),
        query_id: "alias-delegate".to_owned(),
        instruction: "continue".to_owned(),
        role: Some(role.clone()),
        input_stats: Default::default(),
        tool_call_id: None,
        task_name: None,
        parent_agent: None,
    };
    let pending = h
        .prepare_start_agent_request(&source, request)
        .expect("preliminary admission ignores missing preview")
        .expect("new request");
    let cid = pending.cid.clone();
    h.begin_start_operation(pending);
    assert_eq!(selected(&h, &cid), capable);
    h.validate_startup_required_tools()
        .expect("loaded contexts retain their chosen route");

    // An unavailable selected destination fails before a new identity is
    // accepted.
    h.set_provider_models(&crate::test_connection_id("alias-owner"), Vec::new());
    let before = event_log_events(&h)
        .iter()
        .filter(|event| matches!(event, Event::AgentStarted(_)))
        .count();
    assert!(
        h.try_create_durable_user_agent("s1".parse().expect("session"), &role)
            .is_err()
    );
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(event, Event::AgentStarted(_)))
            .count(),
        before
    );
}

/// Exercises both idle completion and the owned post-compaction inference.
fn assert_context_boundary(resume: bool) {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let config = td.path().join("config");
    let mut h = quiet_provider_harness(&state).expect("harness");
    configure_alias(&mut h, &config);
    quota(&mut h, "first", 1, 9000);
    quota(&mut h, "second", 1, 1000);
    let cid = ensure_test_user_agent(&mut h);
    assert_eq!(selected(&h, &cid), ModelId::from("second/model"));

    quota(&mut h, "first", 2, 0);
    quota(&mut h, "second", 2, 9500);
    h.refresh_provider_models_and_publish_state();
    assert_eq!(selected(&h, &cid), ModelId::from("second/model"));
    let role = h.config.selected_role.clone();
    let other = h.create_durable_user_agent("s1".parse().expect("session"), &role);
    assert_eq!(selected(&h, &other), ModelId::from("first/model"));
    assert_eq!(selected(&h, &cid), ModelId::from("second/model"));

    let agent_id = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .agent_id
        .clone()
        .expect("id");
    h.publish_for_agent(
        &cid,
        Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
            internal_content: None,
            delayed: false,
            inference_activation: false,
            agent_id: agent_id.clone(),
            text: "continue this conversation".to_owned(),
            trusted_internal_spans: Vec::new(),
            message_class: tau_proto::PromptMessageClass::User,
            internal_kind: None,
            originator: tau_proto::PromptOriginator::User,
            submission_source: tau_proto::PromptSubmissionSource::HumanUi,
            display_name: None,
            ctx_id: None,
        }),
    );
    let cut = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .head
        .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node);
    let transaction_id =
        tau_proto::CompactionTransactionId::parse("ct-alias-context").expect("transaction");
    let compact_prompt_id = tau_proto::AgentPromptId::parse("ap-alias-context").expect("prompt id");
    h.publish_for_agent(
        &cid,
        Event::AgentStandaloneCompactionStarted(tau_proto::AgentStandaloneCompactionStarted {
            agent_id: agent_id.clone(),
            transaction_id: transaction_id.clone(),
            compact_prompt_id: compact_prompt_id.clone(),
            cut,
            resume_through: resume.then_some(cut),
            model: "second/model".into(),
            operation: tau_proto::PromptOperation::StandaloneCompaction,
            originator: tau_proto::PromptOriginator::User,
            supersedes: None,
            trigger: tau_proto::StandaloneCompactionTrigger::Manual,
        }),
    );
    let boundary = tau_proto::AgentCompacted {
        effectiveness: None,
        compaction_input_bytes: None,
        original_input_tokens: None,
        compaction_output_tokens: None,
        agent_id: agent_id.clone(),
        transaction_id,
        cut,
        suffix_end: cut,
        compact_prompt_id,
        model: "second/model".into(),
        operation: tau_proto::PromptOperation::StandaloneCompaction,
        replacement_window: vec![ContextItem::Message(MessageItem {
            provider_content: Vec::new(),
            role: ContextRole::Assistant,
            content: vec![ContentPart::Text {
                text: "portable summary".to_owned(),
            }],
            phase: None,
            responses_raw_json: None,
        })],
    };
    let mut rejected = boundary.clone();
    rejected.model = "first/model".into();
    h.publish_for_agent(&cid, Event::AgentCompacted(rejected));
    assert_eq!(selected(&h, &cid), ModelId::from("second/model"));
    h.publish_for_agent(&cid, Event::AgentCompacted(boundary));
    assert_eq!(selected(&h, &cid), ModelId::from("first/model"));
    assert!(
        event_log_events(&h)
            .iter()
            .any(|event| matches!(event, Event::AgentCompacted(result)
            if result.model == ModelId::from("second/model")))
    );
    if resume {
        let checkpoints: Vec<_> = event_log_events(&h)
            .into_iter()
            .filter_map(|event| match event {
                Event::AgentInferenceDispatchStarted(checkpoint)
                    if checkpoint.agent_id == agent_id =>
                {
                    Some(checkpoint)
                }
                _ => None,
            })
            .collect();
        assert_eq!(checkpoints.len(), 1);
        assert_eq!(checkpoints[0].model, ModelId::from("first/model"));
    }

    quota(&mut h, "first", 3, 9500);
    quota(&mut h, "second", 3, 0);
    assert_eq!(selected(&h, &cid), ModelId::from("first/model"));
    assert_eq!(selected(&h, &other), ModelId::from("first/model"));
    if resume {
        assert!(event_log_events(&h).iter().any(|event| {
            matches!(event, Event::AgentPromptCreated(prompt)
                if prompt.agent_id == agent_id
                    && prompt.operation == tau_proto::PromptOperation::Inference
                    && prompt.model == ModelId::from("first/model"))
        }));
    } else {
        let prompt = h
            .prepare_agent_prompt_for_dispatch(&cid)
            .expect("materialize successor");
        assert_eq!(prompt.model, ModelId::from("first/model"));
    }
    h.shutdown().expect("shutdown");
    drop(h);
    wait_for_session_unlock(&state, "s1");

    let mut restored =
        quiet_provider_harness_with_start_reason(&state, tau_proto::SessionStartReason::Resume)
            .expect("cold load");
    configure_alias(&mut restored, &config);
    quota(&mut restored, "first", 1, 9500);
    quota(&mut restored, "second", 1, 0);
    assert!(
        restored
            .agent_runtime
            .agent_registry
            .agents
            .contains_key(&cid),
        "restore notices: {:?}",
        event_log_events(&restored)
            .into_iter()
            .filter_map(|event| match event {
                Event::HarnessNotice(notice) => Some(notice.message),
                _ => None,
            })
            .collect::<Vec<_>>()
    );
    assert_eq!(selected(&restored, &cid), ModelId::from("second/model"));
    assert!(
        restored.agent_runtime.agent_registry.agents[&cid]
            .identity
            .model_override
            .is_none()
    );
}
