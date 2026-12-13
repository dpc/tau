//! Provider-facing policy checks independent of the optional Python worker.

use super::*;

#[test]
fn exec_only_rejects_direct_calls_even_to_catalog_tools() {
    for grant_exec in [false, true] {
        let state = TempDir::new().expect("test state");
        let mut h = quiet_provider_harness(state.path()).expect("harness");
        h.config.accepted_harness_settings.startup.codemode =
            path_tau_config_settings::Codemode::ExecOnly;
        h.install_internal_tool_handlers(Vec::new());
        connect_ready_configured_extension(
            &mut h,
            "nested-owner",
            "nested-owner",
            tau_proto::ClientKind::Tool,
        );
        let mut spec = shared_test_tool_spec("structured");
        spec.exec_signature = Some("() -> dict".into());
        spec.enabled_by_default = true;
        h.tool_routing
            .registry
            .register(&crate::test_connection_id("nested-owner"), spec);
        if grant_exec {
            h.config
                .available_roles
                .get_mut(&h.config.selected_role)
                .expect("configured role")
                .enable_tools
                .push(ToolName::new("exec"));
        }
        let role = h.config.selected_role.clone();
        h.config
            .available_roles
            .get_mut(&role)
            .expect("configured role")
            .required_tools
            .push(ToolName::new("structured"));
        assert_eq!(
            h.validate_required_tools_for_role(&role).is_ok(),
            grant_exec
        );
        if grant_exec {
            h.config.tool_policy.canonical_main_only = vec![ToolName::new("exec")];
            assert!(matches!(
                h.prepare_tool_surface_for_dispatch(
                    &role,
                    &crate::parse_agent_id("side"),
                    &"test/model".into()
                ),
                Err(PromptSurfaceError::RequiredToolsUnavailable(_))
            ));
            h.config.tool_policy.canonical_main_only.clear();
        } else {
            h.config
                .available_roles
                .get_mut(&role)
                .expect("configured role")
                .required_tools
                .clear();
        }
        let cid = ensure_test_user_agent(&mut h);
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("test".into()))
            .expect("dispatch");
        let prompt = read_nth_prompt_created(&h, 0);
        assert_eq!(prompt.tools.len(), usize::from(grant_exec));
        assert_eq!(
            prompt.system_prompt.contains("structured() -> dict"),
            grant_exec
        );
        assert_eq!(
            prompt
                .system_prompt
                .contains("The only tool you can call directly is `exec`."),
            grant_exec
        );
        assert!(!prompt.system_prompt.contains("Prefer `exec`"));
        h.handle_provider_response_finished(provider_tool_response(
            &prompt,
            "direct",
            "structured",
            tau_proto::json_to_cbor(&serde_json::json!({})),
        ))
        .expect("handle response");
        assert!(event_log_contains_any_source(
            &h,
            |event| matches!(event, Event::ProviderToolError(error) if error.call_id.as_str() == "direct")
        ));
        assert!(!event_log_contains_any_source(
            &h,
            |event| matches!(event, Event::ToolStarted(start) if start.call_id.as_str() == "direct")
        ));
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn exec_only_selects_nested_search_instead_of_hosted_search() {
    let state = TempDir::new().expect("test state");
    let mut h = quiet_provider_harness(state.path()).expect("harness");
    h.config.accepted_harness_settings.startup.codemode =
        path_tau_config_settings::Codemode::ExecOnly;
    h.install_internal_tool_handlers(Vec::new());
    enable_remote_compaction_for_test_model(&mut h);
    let model = tau_proto::ModelId::from("test/model");
    h.provider_runtime
        .model_info
        .get_mut(&model)
        .expect("model")
        .hosted_tool_capabilities
        .push(tau_proto::ProviderHostedToolCapability::WebSearch {
            access_modes: vec![tau_proto::ProviderWebSearchAccess::Cached],
            supports_allowed_domains: true,
            supports_context_size: true,
        });
    let role = h.config.selected_role.clone();
    let policy = h
        .config
        .available_roles
        .get_mut(&role)
        .expect("configured role");
    policy
        .enable_tools
        .extend(["exec", "web_search"].map(ToolName::new));
    policy.web_tools = serde_json::from_value(
        serde_json::json!({"search":{"unavailable":"error", "candidates": {
            "native":{"enable":true,"priority":10,"kind":"model_provider","access":"cached"},
            "external":{"enable":true,"priority":20,"kind":"tool","tool":"external_search"}
        }},"fetch":{"unavailable":"omit", "candidates":{
            "external":{"enable":true,"priority":20,"kind":"tool","tool":"external_fetch"}
        }}}),
    )
    .expect("web policy");
    let cid = ensure_test_user_agent(&mut h);
    assert!(matches!(
        h.prepare_tool_surface_for_dispatch(&role, &cid, &model),
        Err(PromptSurfaceError::WebUnavailable(_))
    ));
    let mut spec = shared_test_tool_spec("external_search");
    spec.model_visible_name = Some(ToolName::new("web_search"));
    spec.exec_signature = Some("(query: str) -> dict".into());
    spec.tags
        .push(tau_proto::ToolTag::new(tau_proto::WEB_SEARCH_TOOL_TAG));
    h.tool_routing
        .registry
        .register(&crate::test_connection_id("web"), spec);
    h.config
        .available_roles
        .get_mut(&role)
        .expect("configured role")
        .required_tools
        .push(ToolName::new("web_search"));
    h.validate_required_tools_for_role_model(&role, Some(&model))
        .expect("nested search satisfies requirement");
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("test".into()))
        .expect("dispatch");
    let prompt = read_nth_prompt_created(&h, 0);
    assert!(prompt.hosted_tools.is_empty());
    assert!(
        prompt
            .system_prompt
            .contains("web_search(query: str) -> dict")
    );
    h.shutdown().expect("shutdown");
}
