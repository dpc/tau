//! Tests for rendered previews behavior.

use super::*;

/// Full prompt previews use ordinary ephemeral identities, so their capability
/// template must not advertise tools restricted to the committed main.
#[test]
fn canonical_main_tools_are_hidden_from_full_prompt_preview() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let role = h.config.selected_role.clone();
    let spec = shared_test_tool_spec("bot_zulip_send");
    h.tool_routing
        .registry
        .register(&crate::test_connection_id("preview-tools"), spec.clone());
    h.prompt_coordination
        .context_discovery
        .system_prompt_templates
        .insert(
            "main-only-preview".to_owned(),
            "allowed={{tool_available capabilities.tools \"bot_zulip_send\"}}".to_owned(),
        );
    h.config
        .available_roles
        .get_mut(&role)
        .expect("role")
        .prompt_override = Some("main-only-preview".to_owned());
    let ordinary = request_rendered_prompt(&mut h, &role, false);
    assert!(
        ordinary
            .prompt
            .expect("ordinary prompt")
            .contains("allowed=true")
    );
    h.config.tool_policy.canonical_main_only = vec![spec.name];
    let restricted = request_rendered_prompt(&mut h, &role, false);
    assert_eq!(restricted.error, None);
    assert!(
        restricted
            .prompt
            .expect("restricted prompt")
            .contains("allowed=false")
    );
    h.shutdown().expect("shutdown");
}

/// A role may enable status trailers without providing a callable prerequisite
/// or advertising a tool to a custom system prompt.
#[test]
fn status_selector_is_not_a_preview_tool_or_callable_prerequisite() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    h.install_internal_tool_handlers(vec![std::sync::Arc::new(RejectingStatusTool)]);
    let role = h.config.selected_role.clone();
    h.prompt_coordination
        .context_discovery
        .system_prompt_templates
        .insert(
            "status-preview".to_owned(),
            "callable={{tool_available capabilities.tools \"status\"}}".to_owned(),
        );
    h.config
        .available_roles
        .get_mut(&role)
        .expect("role")
        .prompt_override = Some("status-preview".into());
    let preview = request_rendered_prompt(&mut h, &role, false);
    assert!(preview.prompt.expect("preview").contains("callable=false"));
    h.config
        .available_roles
        .get_mut(&role)
        .expect("role")
        .required_tools = vec![ToolName::new("status")];
    assert!(
        h.validate_required_tools_for_role_model(&role, None)
            .expect_err("no callable status")
            .contains("`status`")
    );
    h.shutdown().expect("shutdown");
}

/// A prospective role's preview must use its own filtered bootstrap and skill
/// advertisement, never the selected UI role or raw session AGENTS inventory.
#[test]
fn context_role_preview_uses_requested_role_for_skills_and_agents() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let selected = h.config.selected_role.clone();
    let requested = "preview-context-role";
    h.config.available_roles.insert(
        requested.to_owned(),
        h.config.available_roles[&selected].clone(),
    );
    let path = td.path().join("preview-only.md");
    std::fs::write(
        &path,
        "---\nname: preview-only\ndescription: preview-only\n---\nbody",
    )
    .expect("skill");
    h.apply_fixture_session(
        &crate::test_connection_id("preview-source"),
        tau_proto::ExtensionSessionDiscoverySnapshotDeclared {
            catalog: None,
            session_id: h.session_runtime.current_session_id.clone(),
            frontmatter_diagnostics: Vec::new(),
            skills: vec![tau_proto::DiscoverySkillCandidate {
                scope: tau_proto::DiscoveryScope::Other,
                visibility: tau_proto::ContextVisibility {
                    only_roles: Some(vec![requested.to_owned()]),
                    ..Default::default()
                },
                name: "preview-only".into(),
                description: "preview-only advertisement".to_owned(),
                file_path: path,
                add_to_prompt: true,
                user_invocable: true,
                disable_model_invocation: false,
                argument_hint: None,
                sampled_modified: None,
            }],
            agents_files: vec![
                tau_proto::DiscoveryAgentsFile {
                    scope: tau_proto::DiscoveryScope::Other,
                    display_path: None,
                    file_path: td.path().join("AGENTS.requested.md"),
                    content: format!("---\nonly-roles: [{requested}]\n---\nREQUESTED BOOTSTRAP"),
                },
                tau_proto::DiscoveryAgentsFile {
                    scope: tau_proto::DiscoveryScope::Other,
                    display_path: None,
                    file_path: td.path().join("AGENTS.selected.md"),
                    content: format!("---\nonly-roles: [{selected}]\n---\nSELECTED BOOTSTRAP"),
                },
            ],
        },
    );
    let result = request_rendered_prompt(&mut h, requested, true);
    assert_eq!(result.error, None);
    let prompt = result.prompt.expect("prompt");
    assert!(prompt.contains("REQUESTED BOOTSTRAP"));
    assert!(!prompt.contains("SELECTED BOOTSTRAP"));
    assert!(!prompt.contains("only-roles:"));
    assert!(prompt.contains("preview-only advertisement"));
}

/// Synchronous initialization rejection must return a preview error before the
/// preview caller tries to index the already-unloaded temporary agent.
#[test]
fn context_required_skill_rejection_fails_synchronous_preview_without_panic() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let role = h.config.selected_role.clone();
    h.config
        .available_roles
        .get_mut(&role)
        .expect("role")
        .required_skills = vec!["unavailable".into()];
    let before = h.agent_runtime.agent_registry.agents.len();
    let result = request_rendered_prompt(&mut h, &role, true);
    assert!(result.prompt.is_none());
    assert!(
        result
            .error
            .as_deref()
            .is_some_and(|error| error.contains("initialization was rejected"))
    );
    assert_eq!(h.agent_runtime.agent_registry.agents.len(), before);
    assert!(
        h.prompt_coordination
            .context_discovery
            .pending_agents
            .is_empty()
    );
    assert!(h.runtime_io.publication.pending_error.is_none());
}

fn register_managed_fetch_backings(harness: &mut Harness) {
    let connection_id = crate::test_connection_id("managed-fetch-backings");
    for (name, enabled_by_default) in [
        ("websearch_hybrid_fetch", true),
        ("websearch_exa_fetch", false),
        ("websearch_parallel_fetch", false),
    ] {
        harness.tool_routing.registry.register(
            &connection_id,
            tau_proto::ToolSpec {
                exec_signature: None,
                cancellable: false,
                provider_scope: None,
                name: tau_proto::ToolName::new(name),
                model_visible_name: Some(tau_proto::ToolName::new("web_fetch")),
                description: None,
                tool_type: tau_proto::ToolType::Function,
                parameters: Some(serde_json::json!({"type": "object"})),
                format: None,
                tags: vec![
                    tau_proto::ToolTag::new(tau_proto::TURN_DATA_FETCH_TOOL_TAG),
                    tau_proto::ToolTag::new(tau_proto::WEB_FETCH_TOOL_TAG),
                    tau_proto::ToolTag::new(tau_proto::WEB_REQUESTED_TARGET_DOMAIN_ENFORCEMENT_TAG),
                ],
                enabled_by_default,
                background_support: None,
                examples: Vec::new(),
            },
        );
    }
}

fn enable_public_fetch_name(harness: &mut Harness, role: &str) {
    harness
        .config
        .available_roles
        .get_mut(role)
        .expect("selected role")
        .enable_tools
        .push(tau_proto::ToolName::new("web_fetch"));
}

/// Cancelling a disconnected preview requester must discard its waiting
/// ephemeral agent so a context provider that never becomes ready cannot leak
/// runtime routes or deferred response state.
#[test]
fn disconnect_cancels_pending_rendered_preview() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    let requester = crate::test_connection_id("preview-disconnect-requester");
    let _frames = connect_test_client(&mut h, requester.as_str(), tau_proto::ClientKind::Ui);
    let cid = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    h.prompt_coordination
        .context_discovery
        .pending_rendered_prompts
        .insert(
            agent_id.clone(),
            PendingRenderedPreview {
                requests: vec![PendingRenderedPrompt::Prompt {
                    connection_id: requester.clone(),
                    request_id: "preview-disconnect".to_owned(),
                    role: h.config.selected_role.clone(),
                    enable_agents_md: false,
                }],
                deadline: Instant::now(),
            },
        );

    h.handle_disconnect_at(&requester, Instant::now());

    assert!(
        !h.prompt_coordination
            .context_discovery
            .pending_rendered_prompts
            .contains_key(&agent_id)
    );
    assert!(
        h.runtime_agent_id_for_target_agent(Some(agent_id.as_str()))
            .is_none()
    );
}

/// An extension that never completes per-agent context must hit the bounded
/// preview deadline and release both request state and the temporary agent.
#[test]
fn rendered_preview_context_timeout_cleans_up_agent() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    let cid = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let deadline = Instant::now();
    h.prompt_coordination
        .context_discovery
        .pending_rendered_prompts
        .insert(
            agent_id.clone(),
            PendingRenderedPreview {
                requests: vec![PendingRenderedPrompt::Tools {
                    connection_id: crate::test_connection_id("preview-timeout-requester"),
                    request_id: "preview-timeout".to_owned(),
                    role: h.config.selected_role.clone(),
                }],
                deadline,
            },
        );

    h.process_rendered_preview_deadlines(deadline);

    assert!(
        !h.prompt_coordination
            .context_discovery
            .pending_rendered_prompts
            .contains_key(&agent_id)
    );
    assert!(
        h.runtime_agent_id_for_target_agent(Some(agent_id.as_str()))
            .is_none()
    );
}

/// Both text previews must project competing ordinary search aliases before
/// validating names, just as live dispatch does.
#[test]
fn rendered_prompt_previews_keep_standalone_and_external_search() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let model: tau_proto::ModelId = "test/model".into();
    let owner = h.provider_runtime.model_routes[&model].clone();
    h.provider_runtime
        .model_info
        .get_mut(&model)
        .expect("model")
        .tags
        .push(tau_proto::ModelTag::new(
            tau_proto::StandaloneSearch::MODEL_TAG,
        ));
    let role = h
        .config
        .available_roles
        .get_mut(&h.config.selected_role)
        .expect("role");
    role.enable_tools.push(ToolName::new("web_search"));
    role.prompt_override = Some("search-preview".into());
    h.prompt_coordination.context_discovery.system_prompt_templates.insert(
        "search-preview".into(),
        "{{agent_id}} native={{tool_available capabilities.tools \"web_search\"}} external={{tool_available capabilities.tools \"web_search_external\"}}".into(),
    );
    for (name, connection, scope) in [
        (
            tau_proto::StandaloneSearch::tool_name(&model.provider),
            owner,
            Some(model.provider.clone()),
        ),
        (
            ToolName::new("websearch_hybrid_search"),
            crate::test_connection_id("external"),
            None,
        ),
    ] {
        let mut tool = shared_test_tool_spec(name.as_str());
        tool.model_visible_name = Some(ToolName::new("web_search"));
        tool.tags
            .push(tau_proto::ToolTag::new(tau_proto::WEB_SEARCH_TOOL_TAG));
        tool.provider_scope = scope;
        h.tool_routing.registry.register(&connection, tool);
    }
    let (system, full, _) = shell_allowlist::previews(&mut h);
    for prompt in [system, full] {
        assert!(
            prompt.contains("dev-preview-agent native=true external=true"),
            "{prompt}"
        );
    }
}

/// Developer tool previews must expose the same post-policy ordinary/hosted
/// surface as live dispatch for native replacement, ordinary fallback, and
/// unavailable exact-route metadata.
#[test]
fn rendered_tool_preview_matches_live_web_tool_materialization() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    let role = h.config.selected_role.clone();
    let model = tau_proto::ModelId::from("test/model");
    let cid = h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), &role);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let connection_id = crate::test_connection_id("web-preview-tools");
    for (name, alias, tags) in [
        (
            "websearch_hybrid_search",
            "web_search",
            vec![tau_proto::WEB_SEARCH_TOOL_TAG],
        ),
        (
            "websearch_hybrid_fetch",
            "web_fetch",
            vec![
                tau_proto::WEB_FETCH_TOOL_TAG,
                tau_proto::WEB_REQUESTED_TARGET_DOMAIN_ENFORCEMENT_TAG,
            ],
        ),
    ] {
        h.tool_routing.registry.register(
            &connection_id,
            tau_proto::ToolSpec {
                exec_signature: None,
                cancellable: false,
                provider_scope: None,
                name: tau_proto::ToolName::new(name),
                model_visible_name: Some(tau_proto::ToolName::new(alias)),
                description: None,
                tool_type: tau_proto::ToolType::Function,
                parameters: Some(serde_json::json!({"type": "object"})),
                format: None,
                tags: tags.into_iter().map(tau_proto::ToolTag::new).collect(),
                enabled_by_default: true,
                background_support: None,
                examples: Vec::new(),
            },
        );
    }

    let model_info = h
        .provider_runtime
        .model_info
        .get_mut(&model)
        .expect("quiet provider model metadata");
    model_info.hosted_tool_capabilities =
        vec![tau_proto::ProviderHostedToolCapability::WebSearch {
            access_modes: vec![tau_proto::ProviderWebSearchAccess::Cached],
            supports_allowed_domains: true,
            supports_context_size: true,
        }];

    let native_preview = h
        .prepare_prompt_surface_for_preview(&role, &agent_id, &model)
        .expect("native preview")
        .into_tool_surface();
    let native_live = h
        .prepare_tool_surface_for_dispatch(&role, &agent_id, &model)
        .expect("native live surface");
    assert_eq!(native_preview, native_live);
    assert!(matches!(
        native_preview.1.as_slice(),
        [tau_proto::HostedToolDefinition::WebSearch {
            access: tau_proto::ProviderWebSearchAccess::Cached,
            ..
        }]
    ));
    assert!(
        native_preview
            .0
            .iter()
            .any(|tool| tool.name.as_str() == "websearch_hybrid_search"
                && tool.model_visible_name == Some(ToolName::new("web_search_external")))
    );
    assert!(
        native_preview
            .0
            .iter()
            .any(|tool| tool.name.as_str() == "websearch_hybrid_fetch")
    );

    h.config
        .available_roles
        .get_mut(&role)
        .expect("role")
        .required_tools = vec![ToolName::new("web_search_external")];
    h.validate_required_tools_for_role_model(&role, Some(&model))
        .expect("alias provisioned");
    h.config.tool_policy.canonical_main_only = vec![ToolName::new("websearch_hybrid_search")];
    assert!(
        matches!(h.prepare_tool_surface_for_dispatch(&role, &agent_id, &model),
        Err(crate::harness::prompt_materialization::PromptSurfaceError::RequiredToolsUnavailable(message))
            if message.contains("web_search_external"))
    );
    h.config.tool_policy.canonical_main_only.clear();
    h.config
        .available_roles
        .get_mut(&role)
        .expect("role")
        .required_tools
        .clear();

    h.provider_runtime
        .model_info
        .get_mut(&model)
        .expect("quiet provider model metadata")
        .hosted_tool_capabilities
        .clear();
    let fallback_preview = h
        .prepare_prompt_surface_for_preview(&role, &agent_id, &model)
        .expect("ordinary fallback preview")
        .into_tool_surface();
    let fallback_live = h
        .prepare_tool_surface_for_dispatch(&role, &agent_id, &model)
        .expect("ordinary fallback live surface");
    assert_eq!(fallback_preview, fallback_live);
    assert!(fallback_preview.1.is_empty());
    assert!(
        fallback_preview
            .0
            .iter()
            .any(|tool| tool.name.as_str() == "websearch_hybrid_search")
    );

    h.provider_runtime.model_info.remove(&model);
    assert!(matches!(
        h.prepare_prompt_surface_for_preview(&role, &agent_id, &model),
        Err(PromptSurfaceError::WebUnavailable(message))
            if message.contains("model capability metadata is unavailable")
    ));
}

/// Public-name enablement makes every managed fetch backing eligible, while
/// logical-web policy still exposes only its configured ordinary winner.
#[test]
fn exact_web_materialization_projects_managed_fetch_family_before_collision_check() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    let role = h.config.selected_role.clone();
    let model = h
        .config
        .selected_model
        .clone()
        .expect("quiet provider selected model");
    let cid = h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), &role);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    register_managed_fetch_backings(&mut h);
    enable_public_fetch_name(&mut h, &role);

    let (tools, hosted) = h
        .prepare_tool_surface_for_dispatch(&role, &agent_id, &model)
        .expect("configured fetch winner");
    assert!(hosted.is_empty());
    let fetches = tools
        .iter()
        .filter(|tool| tool.name.as_str() == "websearch_hybrid_fetch")
        .count();
    assert_eq!(fetches, 1);
    assert!(
        tools.iter().all(|tool| {
            !matches!(
                tool.name.as_str(),
                "websearch_exa_fetch" | "websearch_parallel_fetch"
            )
        }),
        "{tools:#?}"
    );

    h.tool_routing.registry.register(
        &crate::test_connection_id("unrelated-fetch-alias"),
        tau_proto::ToolSpec {
            exec_signature: None,
            cancellable: false,
            provider_scope: None,
            name: tau_proto::ToolName::new("unrelated_fetch"),
            model_visible_name: Some(tau_proto::ToolName::new("web_fetch")),
            description: None,
            tool_type: tau_proto::ToolType::Function,
            parameters: Some(serde_json::json!({"type": "object"})),
            format: None,
            tags: Vec::new(),
            enabled_by_default: false,
            background_support: None,
            examples: Vec::new(),
        },
    );
    assert!(matches!(
        h.prepare_tool_surface_for_dispatch(&role, &agent_id, &model),
        Err(PromptSurfaceError::DuplicateToolName(name)) if name == "web_fetch"
    ));
}

/// Metadata-less developer introspection selects the configured ordinary fetch
/// implementation and retains its existing provisional-resolution warning.
#[test]
fn rendered_tool_preview_without_model_metadata_projects_managed_fetch_family() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    let role = h.config.selected_role.clone();
    register_managed_fetch_backings(&mut h);
    enable_public_fetch_name(&mut h, &role);
    h.provider_runtime.model_info.clear();
    let preview = request_rendered_prompt(&mut h, &role, false);
    assert_eq!(preview.error, None);
    assert!(preview.prompt.is_some());
    let requester = crate::test_connection_id("provisional-web-preview");
    let frames = connect_test_client(&mut h, requester.as_str(), tau_proto::ClientKind::Ui);

    h.send_rendered_tool_definitions_result(
        &requester,
        tau_proto::GetRenderedToolDefinitions {
            request_id: "provisional-web-preview".to_owned(),
            role: Some(role.clone()),
        },
    );

    let frames = frames.lock().expect("preview frames");
    let result = frames
        .iter()
        .find_map(|routed| match &routed.frame {
            HarnessOutputMessage::RenderedToolDefinitionsResult(result)
                if result.request_id == "provisional-web-preview" =>
            {
                Some(result)
            }
            _ => None,
        })
        .expect("rendered tool definitions");
    assert_eq!(result.error, None);
    assert!(result.hosted_tools.is_empty());
    assert_eq!(
        result.warnings,
        vec![format!(
            "role `{role}` has no exact model capability metadata; provider-native replacement could not be resolved, so ordinary tool entries are provisional"
        )]
    );
    let tools = result.tools.as_ref().expect("provisional ordinary tools");
    assert!(
        tools
            .iter()
            .any(|tool| tool.name.as_str() == "websearch_hybrid_fetch")
    );
    assert!(tools.iter().all(|tool| {
        !matches!(
            tool.name.as_str(),
            "websearch_exa_fetch" | "websearch_parallel_fetch"
        )
    }));
}

/// Without a projected web pair, this name has ordinary precedence and
/// reconnect behavior even on routes that support scoped extensions.
#[test]
fn unprojected_web_search_external_is_an_ordinary_alias() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("start");
    let role = h.config.selected_role.clone();
    let model = tau_proto::ModelId::from("test/model");
    let owner = h.provider_runtime.model_routes[&model].clone();
    let alias = ToolName::new("web_search_external");
    let mut generic = shared_test_tool_spec("generic_search");
    generic.model_visible_name = Some(alias.clone());
    generic.description = Some("custom".into());
    h.tool_routing
        .registry
        .register(&crate::test_connection_id("generic"), generic.clone());
    assert!(
        h.selected_backing_connections(std::slice::from_ref(&generic))
            .0
            .is_empty()
    );
    let mut scoped = generic;
    scoped.name = ToolName::new("scoped_search");
    scoped.provider_scope = Some(model.provider.clone());
    h.tool_routing.registry.register(&owner, scoped);
    let (_, tools, _) = h
        .prepare_prompt_surface_for_dispatch(&role, None, None, &model, false, false)
        .expect("ordinary selection");
    let selected = tools
        .iter()
        .filter(|tool| tool.model_visible_name.as_ref() == Some(&alias))
        .collect::<Vec<_>>();
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].name.as_str(), "scoped_search");
    assert_eq!(selected[0].description.as_deref(), Some("custom"));
    h.shutdown().expect("shutdown");
}
