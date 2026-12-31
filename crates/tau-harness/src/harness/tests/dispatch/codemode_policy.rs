//! Provider-facing policy checks independent of the optional Python worker.

use super::*;

/// Reconnecting an extension cannot expand or redirect an accepted catalog.
#[test]
fn automatic_exec_requires_current_registration_and_stable_backing() {
    let state = TempDir::new().expect("test state");
    let mut h = quiet_provider_harness(state.path()).expect("harness");
    h.config.accepted_harness_settings.startup.codemode =
        path_tau_config_settings::Codemode::Hybrid.into();
    h.install_internal_tool_handlers(Vec::new());
    h.config
        .available_roles
        .get_mut(&h.config.selected_role)
        .expect("role")
        .enable_tools
        .push(ToolName::new("exec"));
    for name in ["legacy", "before_views", "current", "replacement"] {
        connect_ready_configured_extension(&mut h, name, name, tau_proto::ClientKind::Tool);
    }
    let legacy = crate::test_connection_id("legacy");
    let before_views = crate::test_connection_id("before_views");
    let current = crate::test_connection_id("current");
    let replacement = crate::test_connection_id("replacement");
    h.runtime_io
        .bus
        .set_protocol_version(&legacy, tau_proto::ProtocolVersion::new(29, 42));
    h.runtime_io
        .bus
        .set_protocol_version(&before_views, tau_proto::ProtocolVersion::new(29, 43));
    let cases = [
        (&legacy, "old_auto", None, false),
        (&legacy, "old_explicit", Some("() -> dict"), true),
        (&legacy, "old_invalid", Some("invalid"), false),
        (&current, "new_auto", None, true),
        (&current, "new_invalid", Some("invalid"), true),
        (&before_views, "stream_auto", None, false),
        (&before_views, "stream_old", Some("() -> str"), false),
        (&current, "stream_new", Some("() -> str"), true),
    ];
    for (source, name, hint, _) in cases {
        let mut spec = shared_test_tool_spec(name);
        spec.exec_signature = hint.map(str::to_owned);
        if name.starts_with("stream_") {
            spec.tags
                .push(tau_proto::ToolTag::new(tau_proto::TOOL_OUTPUT_STREAM_TAG));
        }
        h.tool_routing.registry.register(source, spec);
    }
    let cid = ensure_test_user_agent(&mut h);
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("test".into()))
        .expect("dispatch");
    let prompt = read_nth_prompt_created(&h, 0);
    let outer = ToolCallId::from("outer");
    h.prompt_coordination
        .prompt_runtime
        .record_tool_call_prompt(outer.clone(), prompt.agent_prompt_id);
    for (_, name, _, enabled) in cases {
        assert_eq!(
            prompt
                .system_prompt
                .lines()
                .any(|l| l.starts_with(&format!("{name}("))),
            enabled
        );
        assert_eq!(
            h.exec_target(&cid, &outer, &ToolName::new(name)).is_ok(),
            enabled
        );
    }
    for (source, name) in [
        (&legacy, "old_auto"),
        (&current, "new_auto"),
        (&before_views, "stream_old"),
        (&current, "stream_new"),
    ] {
        let spec = h
            .tool_routing
            .registry
            .resolve_provider(name)
            .expect("registered tool")
            .tool
            .clone();
        assert!(h.tool_routing.registry.unregister(source, name));
        h.tool_routing.registry.register(&replacement, spec);
        assert!(h.exec_target(&cid, &outer, &ToolName::new(name)).is_err());
    }
    let mut changed = shared_test_tool_spec("new_invalid");
    changed.parameters = Some(serde_json::json!({"type":"object","additionalProperties":false}));
    h.tool_routing.registry.register(&current, changed);
    assert!(
        h.exec_target(&cid, &outer, &ToolName::new("new_invalid"))
            .is_err()
    );
    h.shutdown().expect("shutdown");
}

#[test]
fn exec_only_rejects_direct_calls_even_to_catalog_tools() {
    for (grant_exec, grant_wait) in [(false, false), (false, true), (true, false), (true, true)] {
        let state = TempDir::new().expect("test state");
        let mut h = quiet_provider_harness(state.path()).expect("harness");
        enable_exclusive_codemode(&mut h);
        connect_ready_configured_extension(
            &mut h,
            "nested-owner",
            "nested-owner",
            tau_proto::ClientKind::Tool,
        );
        let mut spec = shared_test_tool_spec("structured");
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
        if !grant_wait {
            h.config
                .available_roles
                .get_mut(&role)
                .expect("configured role")
                .disable_tools
                .push(ToolName::new("wait"));
        }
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
        assert_eq!(
            prompt.tools.len(),
            usize::from(grant_exec) + usize::from(grant_wait)
        );
        assert_eq!(
            prompt.tools.iter().any(|spec| spec.name.as_str() == "wait"),
            grant_wait
        );
        assert_eq!(prompt.system_prompt.contains("More families:"), grant_exec);
        assert_eq!(
            prompt
                .system_prompt
                .contains("Call catalog functions as Python"),
            grant_exec
        );
        assert_eq!(
            prompt.system_prompt.contains("Use native `wait`"),
            grant_wait
        );
        assert!(!prompt.system_prompt.contains("Prefer `exec`"));
        let rows = invalid_tool_call::markers(|| {
            h.handle_provider_response_finished(provider_tool_response(
                &prompt,
                "direct",
                "structured",
                tau_proto::json_to_cbor(&serde_json::json!({})),
            ))
            .expect("handle response")
        });
        assert_eq!(rows.len(), 1);
        assert!(
            rows[0].starts_with("invalid_tool_call_v1:outer:exec_only:nested_only:"),
            "{rows:?}"
        );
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

pub(super) fn enable_exclusive_codemode(h: &mut Harness) {
    h.config.accepted_harness_settings.startup.codemode =
        path_tau_config_settings::Codemode::ExecOnly.into();
    let handlers = std::mem::take(&mut h.tool_routing.internal_tool_handlers);
    h.install_internal_tool_handlers(handlers);
}

/// Stamp only exclusive exec invocations before publication, including calls
/// that fail validation before reaching a worker.
#[test]
fn exclusive_exec_terminal_carries_invocation_display() {
    use path_tau_config_settings::Codemode::{ExecOnly, Hybrid};

    for (mode, raw) in [(ExecOnly, false), (ExecOnly, true), (Hybrid, false)] {
        let state = TempDir::new().expect("test state");
        let mut h = quiet_provider_harness(state.path()).expect("harness");
        h.config.accepted_harness_settings.startup.codemode = mode.into();
        h.install_internal_tool_handlers(Vec::new());
        h.config
            .available_roles
            .get_mut(&h.config.selected_role)
            .expect("configured role")
            .enable_tools
            .push(ToolName::new("exec"));
        if raw {
            h.provider_runtime
                .model_info
                .get_mut(&"test/model".into())
                .expect("model")
                .supported_tool_types
                .push(tau_proto::ToolType::Custom);
        }
        let cid = ensure_test_user_agent(&mut h);
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("test".into()))
            .expect("dispatch");
        let prompt = read_nth_prompt_created(&h, 0);
        let mut response = provider_tool_response(
            &prompt,
            "python",
            "exec",
            tau_proto::json_to_cbor(&serde_json::json!({
                "code": "print('submitted')",
                "vm_id": "research",
                "wait_seconds": 0,
            })),
        );
        if raw {
            let ContextItem::ToolCall(call) = &mut response.output_items[0] else {
                unreachable!()
            };
            call.tool_type = tau_proto::ToolType::Custom;
            call.arguments = CborValue::Text(
                "# tau: {\"vm_id\":\"research\",\"wait_seconds\":0}\nprint('submitted')".into(),
            );
        }
        response
            .full_tool_call_displays
            .push(tau_proto::FullToolCallDisplay {
                item_index: 0,
                label: "untrusted".into(),
                text_argument: None,
            });
        h.handle_provider_response_finished(response)
            .expect("publish provider terminal");
        assert!(event_log_contains_any_source(&h, |event| matches!(
            event,
            Event::ProviderResponseFinished(finished)
                if finished.agent_prompt_id == prompt.agent_prompt_id
                    && if mode == ExecOnly {
                        finished.full_tool_call_displays == [tau_proto::FullToolCallDisplay {
                            item_index: 0,
                            label: "research".into(),
                            text_argument: (!raw).then(|| "code".into()),
                        }]
                    } else {
                        finished.full_tool_call_displays.is_empty()
                    }
        )));
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn input_wait_routes_natively_without_a_python_grant() {
    for exclusive in [false, true] {
        check_native_input_wait(exclusive);
    }
}

fn check_native_input_wait(exclusive: bool) {
    let state = TempDir::new().expect("test state");
    let mut h = quiet_provider_harness(state.path()).expect("harness");
    if exclusive {
        enable_exclusive_codemode(&mut h);
    }
    let role = h.config.selected_role.clone();
    h.config
        .available_roles
        .get_mut(&role)
        .expect("configured role")
        .required_tools
        .push(ToolName::new("wait"));
    h.validate_required_tools_for_role(&role)
        .expect("wait satisfies its requirement without exec");

    let cid = ensure_test_user_agent(&mut h);
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("wait for input".into()))
        .expect("dispatch");
    let prompt = read_nth_prompt_created(&h, 0);
    assert!(prompt.system_prompt.contains("Use native `wait`"));
    assert!(!prompt.system_prompt.contains("For child replies"));
    h.handle_provider_response_finished(provider_input_wait_response(&prompt, "native-wait", 1))
        .expect("route wait");
    let deadline = h.next_input_wait_deadline().expect("native wait deadline");
    h.process_runtime_deadlines_at(deadline);
    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ProviderToolResult(result)
            if result.call_id.as_str() == "native-wait"
                && result.result == tau_proto::json_to_cbor(&serde_json::json!({"timed_out": true}))
    )));
    h.shutdown().expect("shutdown");
}

/// The native call reaches the existing self-compaction scheduler without an
/// exec grant, but only if the role opts in.
#[test]
fn exec_only_routes_native_compact_only_when_granted() {
    for granted in [true, false] {
        let state = TempDir::new().expect("test state");
        let mut h = echo_harness(state.path()).expect("harness");
        enable_exclusive_codemode(&mut h);
        install_scheduler_compaction_tools(&mut h);
        h.provider_runtime
            .model_info
            .get_mut(&"echo/model".into())
            .expect("echo model")
            .supports_standalone_compaction = true;
        let role = h.config.selected_role.clone();
        let policy = h.config.available_roles.get_mut(&role).expect("role");
        policy.disable_tools.push(ToolName::new("exec"));
        if granted {
            policy.enable_tools.push(ToolName::new("compact"));
            policy.required_tools.push(ToolName::new("compact"));
            h.validate_required_tools_for_role(&role)
                .expect("compact satisfies its requirement without exec");
        }

        h.submit_user_prompt(test_session_id("s1"), "compact this context".to_owned())
            .expect("dispatch");
        let prompt = read_nth_prompt_created(&h, 0);
        assert!(!prompt.tools.iter().any(|spec| spec.name.as_str() == "exec"));
        assert_eq!(
            prompt
                .tools
                .iter()
                .any(|spec| spec.name.as_str() == "compact"),
            granted
        );
        let call_id = ToolCallId::from("native-compact");
        h.handle_provider_response_finished(provider_compact_call(&prompt, &call_id))
            .expect("handle provider response");
        assert_eq!(
            event_log_contains_any_source(&h, |event| matches!(
                event,
                Event::AgentManualCompactionRequested(request)
                    if request.required_tool_source().initiating_tool_call_id == call_id
                        && request.target_agent_id == prompt.agent_id
            )),
            granted
        );
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn exec_only_selects_hosted_search_or_a_reachable_configured_fallback() {
    let state = TempDir::new().expect("test state");
    let mut h = quiet_provider_harness(state.path()).expect("harness");
    enable_exclusive_codemode(&mut h);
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
        .extend(["web_search", "other_search"].map(ToolName::new));
    policy
        .prompt_fragments
        .push(tau_config::settings::RolePromptFragment {
            name: "test-hosted-search".into(),
            text: r#"{{#if (tool_available capabilities.tools "web_search")}}DIRECT-SEARCH{{/if}}
{{#if (tool_available capabilities.tools "other_search")}}DIRECT-ALIAS{{/if}}"#
                .into(),
            ..Default::default()
        });
    policy.web_tools = serde_json::from_value(
        serde_json::json!({"allowed_domains":["example.com"],"search":{"unavailable":"error", "candidates": {
            "native":{"enable":true,"priority":10,"kind":"model_provider","access":"cached","context_size":"low"},
            "external":{"enable":true,"priority":20,"kind":"tool","tool":"external_search"}
        }},"fetch":{"unavailable":"omit", "candidates":{
            "external":{"enable":true,"priority":20,"kind":"tool","tool":"external_fetch"}
        }}}),
    )
    .expect("web policy");
    let cid = ensure_test_user_agent(&mut h);
    let mut alias = shared_test_tool_spec("web_search");
    alias.model_visible_name = Some(ToolName::new("other_search"));
    alias.exec_signature = Some("(query: str) -> dict".into());
    h.tool_routing
        .registry
        .register(&crate::test_connection_id("alias"), alias);
    let hosted = [tau_proto::HostedToolDefinition::WebSearch {
        access: tau_proto::ProviderWebSearchAccess::Cached,
        context_size: Some(tau_proto::WebSearchContextSize::Low),
        allowed_domains: vec!["example.com".into()],
    }];
    let (tools, hosted_tools) = h
        .prepare_tool_surface_for_dispatch(&role, &cid, &model)
        .expect("hosted search requires no Python grant");
    assert_eq!(hosted_tools, hosted);
    assert!(!tools.iter().any(|tool| tool.name.as_str() == "exec"));
    let mut spec = shared_test_tool_spec("external_search");
    spec.model_visible_name = Some(ToolName::new("web_search"));
    spec.exec_signature = Some("(query: str) -> dict".into());
    spec.tags
        .push(tau_proto::ToolTag::new(tau_proto::WEB_SEARCH_TOOL_TAG));
    spec.tags.push(tau_proto::ToolTag::new(
        tau_proto::WEB_PROVIDER_FILTER_DOMAIN_ENFORCEMENT_TAG,
    ));
    h.tool_routing
        .registry
        .register(&crate::test_connection_id("web"), spec);
    let search_capabilities = std::mem::take(
        &mut h
            .provider_runtime
            .model_info
            .get_mut(&model)
            .expect("model")
            .hosted_tool_capabilities,
    );
    assert!(matches!(
        h.prepare_tool_surface_for_dispatch(&role, &cid, &model),
        Err(PromptSurfaceError::WebUnavailable(_))
    ));
    h.config
        .available_roles
        .get_mut(&role)
        .expect("role")
        .enable_tools
        .push(ToolName::new("exec"));
    let (_, _, fallback_prompt) = h
        .prepare_prompt_surface_for_dispatch(&role, Some(&cid), Some(&cid), &model, false, false)
        .expect("reachable fallback");
    assert!(
        fallback_prompt
            .lines()
            .any(|line| line.starts_with("More families:") && line.contains("web"))
    );
    assert!(!fallback_prompt.contains("DIRECT-SEARCH"));
    h.config
        .available_roles
        .get_mut(&role)
        .expect("configured role")
        .required_tools
        .push(ToolName::new("web_search"));
    h.validate_required_tools_for_role_model(&role, Some(&model))
        .expect("nested search satisfies requirement");
    h.provider_runtime
        .model_info
        .get_mut(&model)
        .expect("model")
        .hosted_tool_capabilities = search_capabilities;
    assert!(
        h.validate_required_tools_for_role_model(&role, Some(&model))
            .is_err()
    );
    h.config
        .available_roles
        .get_mut(&role)
        .expect("role")
        .required_tools
        .clear();
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("test".into()))
        .expect("dispatch");
    let prompt = read_nth_prompt_created(&h, 0);
    assert_eq!(prompt.hosted_tools, hosted);
    assert!(prompt.system_prompt.contains("DIRECT-SEARCH"));
    let outer = tau_proto::ToolCallId::from("web");
    h.prompt_coordination
        .prompt_runtime
        .record_tool_call_prompt(outer.clone(), prompt.agent_prompt_id.clone());
    assert!(
        h.discover(&cid, &outer, "other")
            .contains("other_search(query: str) -> dict")
    );
    assert!(
        !h.discover(&cid, &outer, "web")
            .contains("web_search(query: str) -> dict")
    );
    assert!(!prompt.system_prompt.contains("DIRECT-ALIAS"));
    assert!(
        !prompt
            .system_prompt
            .contains("web_search(query: str) -> dict")
    );
    assert!(prompt.tools.iter().any(|tool| tool.name.as_str() == "exec"));
    assert!(
        !prompt
            .tools
            .iter()
            .any(|tool| tool.name.as_str() == "external_search")
    );
    h.shutdown().expect("shutdown");
}

/// Two agents share a registry but not a tool interface. A model change must
/// not make a direct call valid on an outstanding exclusive prompt.
#[test]
fn codemode_rules_freeze_each_prompt_across_model_switch() {
    let state = TempDir::new().expect("temporary state");
    let mut h = quiet_provider_harness(state.path()).expect("harness");
    h.config.accepted_harness_settings.startup.codemode =
        serde_json::from_value(serde_json::json!([
            {"model":"test/model","mode":"exclusive"},
            {"model":"test/both","mode":"hybrid"}
        ]))
        .expect("policy");
    h.install_internal_tool_handlers(Vec::new());
    let original: tau_proto::ModelId = "test/model".into();
    let both: tau_proto::ModelId = "test/both".into();
    let plain: tau_proto::ModelId = "test/plain".into();
    for id in [&both, &plain] {
        h.provider_runtime.available_models.push(id.clone());
        let mut info = h.provider_runtime.model_info[&original].clone();
        info.id = id.clone();
        h.provider_runtime.model_info.insert(id.clone(), info);
        h.provider_runtime.model_routes.insert(
            id.clone(),
            h.provider_runtime.model_routes[&original].clone(),
        );
    }
    let role = h
        .config
        .available_roles
        .get_mut(&h.config.selected_role)
        .expect("role");
    role.model = Some(original.clone());
    role.enable_tools
        .extend(["exec", "self_info"].map(ToolName::new));
    let mut second = role.clone();
    second.model = Some(both);
    h.config.available_roles.insert("second".into(), second);
    let cid = ensure_test_user_agent(&mut h);
    let other = h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), "second");
    finish_test_agent_context_wait(&mut h, &other);
    for id in [&cid, &other] {
        h.dispatch_prompt_for_agent(id, PendingPrompt::user("test".into()))
            .expect("dispatch");
    }
    let first = read_nth_prompt_created(&h, 0);
    let second = read_nth_prompt_created(&h, 1);
    let has = |p: &tau_proto::AgentPromptCreated, name: &str| {
        p.tools.iter().any(|spec| spec.name.as_str() == name)
    };
    assert!(has(&first, "exec") && !has(&first, "self_info"));
    assert!(has(&second, "exec") && has(&second, "self_info"));
    assert!(second.system_prompt.contains("Prefer `exec`"));
    assert!(!first.system_prompt.contains("Prefer `exec`"));
    h.handle_ui_agent_model_select(
        crate::harness::harness_connection_id(),
        tau_proto::UiAgentModelSelect {
            session_id: test_session_id("s1"),
            target_agent_id: Some(durable_agent_id_for_conversation(&h, &cid)),
            model: plain.clone(),
        },
    )
    .expect("model selection");
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid]
            .identity
            .model_override,
        Some(plain.clone())
    );
    let rows = invalid_tool_call::markers(|| {
        h.handle_provider_response_finished(provider_tool_response(
            &first,
            "direct",
            "self_info",
            tau_proto::json_to_cbor(&serde_json::json!({})),
        ))
        .expect("reject nested-only call")
    });
    assert!(
        rows.iter()
            .any(|row| row.starts_with("invalid_tool_call_v1:outer:exec_only:nested_only:")),
        "{rows:?}"
    );
    // The checkpointed tool continuation belongs to the original model.
    let continuation = read_nth_prompt_created(&h, 2);
    assert_eq!(continuation.model, original);
    assert!(has(&continuation, "exec") && !has(&continuation, "self_info"));
    h.handle_provider_response_finished(provider_text_response(
        &continuation.agent_prompt_id,
        durable_agent_id_for_conversation(&h, &cid),
        "done",
    ))
    .expect("complete turn");
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("new turn".into()))
        .expect("new turn");
    let next = read_nth_prompt_created(&h, 3);
    assert_eq!(next.model, plain);
    assert!(
        !has(&next, "exec") && has(&next, "self_info"),
        "{:?}",
        next.tools
    );
    assert!(
        !next
            .system_prompt
            .contains("Call catalog functions as Python")
    );
    h.shutdown().expect("shutdown");
}

/// The name and arguments alone never authorize streaming on a configured
/// tool while code mode is off.
#[test]
fn configured_exec_monitor_argument_is_not_a_harness_monitor() {
    let state = TempDir::new().expect("directory");
    let mut h = quiet_provider_harness(state.path()).expect("harness");
    connect_ready_configured_extension(&mut h, "external", "external", tau_proto::ClientKind::Tool);
    let mut spec = shared_test_tool_spec("exec");
    spec.parameters =
        Some(serde_json::json!({"type":"object","properties":{"monitor":{"type":"boolean"}}}));
    h.tool_routing
        .registry
        .register(&crate::test_connection_id("external"), spec);
    let cid = ensure_test_user_agent(&mut h);
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("run".into()))
        .expect("prompt");
    let prompt = read_nth_prompt_created(&h, 0);
    assert!(prompt.tools.iter().any(|spec| spec.name.as_str() == "exec"));
    let mut response = provider_tool_response(
        &prompt,
        "external-call",
        "exec",
        tau_proto::json_to_cbor(&serde_json::json!({"monitor":true})),
    );
    response.streamed_tool_items = vec![0];
    h.handle_provider_response_finished(response)
        .expect("dispatch");
    assert!(event_log_contains_any_source(
        &h,
        |e| matches!(e, Event::ProviderResponseFinished(r)
        if r.agent_prompt_id == prompt.agent_prompt_id && r.streamed_tool_items.is_empty())
    ));
    assert!(event_log_contains_any_source(
        &h,
        |e| matches!(e, Event::ToolStarted(r)
        if r.call_id.as_str() == "external-call")
    ));
    h.shutdown().expect("shutdown");
}
