use super::*;

fn add_scheme(h: &mut Harness, raw: bool) {
    h.config.accepted_harness_settings.startup.codemode =
        serde_json::from_value(serde_json::json!([
            {"model":"test/scheme","mode":"exclusive","interpreter":"scheme"},
            {"mode":"hybrid"}
        ]))
        .expect("policy");
    let python = h.runtime_io.codemode.workers[&Interpreter::Python].clone();
    h.runtime_io.codemode.discover_workers(
        &h.config.accepted_harness_settings.startup.codemode,
        &python,
    );
    let original: tau_proto::ModelId = "test/model".into();
    let id: tau_proto::ModelId = "test/scheme".into();
    let mut info = h.provider_runtime.model_info[&original].clone();
    info.id = id.clone();
    if raw {
        info.supported_tool_types.push(tau_proto::ToolType::Custom);
    }
    h.provider_runtime.available_models.push(id.clone());
    h.provider_runtime.model_info.insert(id.clone(), info);
    h.provider_runtime
        .model_routes
        .insert(id, h.provider_runtime.model_routes[&original].clone());
}

fn select(h: &mut Harness, cid: &AgentId, model: &str) {
    h.handle_ui_agent_model_select(
        crate::harness::harness_connection_id(),
        tau_proto::UiAgentModelSelect {
            session_id: test_session_id("s1"),
            target_agent_id: Some(durable_agent_id_for_conversation(h, cid)),
            model: model.into(),
        },
    )
    .expect("switch model");
}

#[test]
fn language_switch_preserves_both_main_vms_and_routes_pending_children() {
    for raw in [false, true] {
        let td = TempDir::new().expect("directory");
        let (mut h, python) = setup(td.path(), true);
        add_scheme(&mut h, raw);
        let cid = ensure_test_user_agent(&mut h);
        select(&mut h, &cid, "test/scheme");
        batch(
            &mut h,
            &python,
            &[("py", "main", "pending = tools.structured()\n'launched'")],
        );
        assert_eq!(snippet_result_for(&mut h, "py").as_text(), Some("launched"));
        let next = read_nth_prompt_created(&h, 1);
        assert_eq!(next.model, python.model);
        pressure::finish(&mut h, next);
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("continue".into()))
            .expect("dispatch");
        let scheme = read_nth_prompt_created(&h, 2);
        let spec = scheme
            .tools
            .iter()
            .find(|spec| spec.name.as_str() == "exec")
            .expect("exec");
        assert!(
            spec.description
                .as_ref()
                .expect("description")
                .contains("Scheme")
        );
        assert_eq!(spec.tool_type == tau_proto::ToolType::Custom, raw);
        if raw {
            assert!(
                matches!(&spec.format, Some(tau_proto::ToolFormat::Grammar{definition,..}) if definition.contains("PRAGMA_LINE: /; tau:"))
            );
        }
        let prompt = &scheme.system_prompt;
        assert!(prompt.contains("structured: () -> dict"));
        assert!(!prompt.contains("Python") && !prompt.contains("tools.status("));
        select(&mut h, &cid, "test/model");
        let launch = r#"(define f (import-tool "functions" "structured"))
(define pending (f))
(signature f)"#;
        batch(&mut h, &scheme, &[("scm", "main", launch)]);
        assert_eq!(
            snippet_result_for(&mut h, "scm").as_text(),
            Some("structured: () -> dict")
        );
        for (outer, value) in [("scm", "scheme"), ("py", "python")] {
            let [id]: [_; 1] = nested_calls(&h, outer, "structured")
                .try_into()
                .expect("one child");
            h.handle_extension_event_inner(
                &crate::test_connection_id("nested-owner"),
                Event::ToolResultReported(final_tool_result(id.as_str(), "structured", value)),
            )
            .expect("complete");
        }
        let next = read_nth_prompt_created(&h, 3);
        assert_eq!(next.model, scheme.model);
        batch(&mut h, &next, &[("scheme-read", "main", "(wait pending)")]);
        assert_eq!(
            snippet_result_for(&mut h, "scheme-read").as_text(),
            Some("scheme")
        );
        let next = read_nth_prompt_created(&h, 4);
        pressure::finish(&mut h, next);
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("resume".into()))
            .expect("dispatch");
        let next = read_nth_prompt_created(&h, 5);
        if raw {
            let items = next.context.flatten();
            let call = items
                .iter()
                .find_map(|item| match item {
                    ContextItem::ToolCall(c) if c.call_id.as_str() == "scm" => Some(c),
                    _ => None,
                })
                .expect("historical Scheme call");
            assert_eq!(
                tau_proto::cbor_text_field(&call.arguments, "vm_id").as_deref(),
                Some("main")
            );
            assert_eq!(
                tau_proto::cbor_text_field(&call.arguments, "code").expect("code"),
                format!("; tau: {{\"vm_id\":\"main\"}}\n{launch}")
            );
        }
        assert_snippet(&mut h, &next, "wait(pending)", "python");
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn pressure_reselects_the_worker_for_each_successor() {
    let td = TempDir::new().expect("directory");
    let (mut h, python) = setup(td.path(), true);
    add_scheme(&mut h, false);
    let cid = ensure_test_user_agent(&mut h);
    h.runtime_io.codemode.session_limit = Some(1);
    batch(&mut h, &python, &[("first", "main", "x = 1")]);
    drive(&mut h, 1);
    let next = read_nth_prompt_created(&h, 1);
    pressure::finish(&mut h, next);
    let other = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    finish_test_agent_context_wait(&mut h, &other);
    select(&mut h, &other, "test/scheme");
    h.dispatch_prompt_for_agent(&other, PendingPrompt::user("try Scheme".into()))
        .expect("dispatch");
    let next = read_nth_prompt_created(&h, 2);
    batch(&mut h, &next, &[("second", "main", "(+ 40 2)")]);
    assert_eq!(snippet_result_for(&mut h, "second").as_text(), Some("42"));
    assert!(
        h.runtime_io
            .codemode
            .reset_notice(&cid)
            .expect("reset")
            .contains("Python")
    );
    let next = read_nth_prompt_created(&h, 3);
    pressure::finish(&mut h, next);
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("back".into()))
        .expect("dispatch");
    let next = read_nth_prompt_created(&h, 4);
    assert_snippet(&mut h, &next, "40 + 3", "43");
    assert!(
        h.runtime_io
            .codemode
            .reset_notice(&other)
            .expect("reset")
            .contains("Scheme")
    );
    h.shutdown().expect("shutdown");
}

#[test]
fn missing_scheme_worker_is_not_a_python_fallback() {
    let td = TempDir::new().expect("directory");
    let (mut h, prompt) = setup(td.path(), true);
    let python = td.path().join("tau-codemode-worker");
    symlink(
        &h.runtime_io.codemode.workers[&Interpreter::Python],
        &python,
    )
    .expect("link");
    h.runtime_io
        .codemode
        .workers
        .insert(Interpreter::Python, python);
    add_scheme(&mut h, false);
    let cid = ensure_test_user_agent(&mut h);
    h.runtime_io.codemode.session_limit = Some(1);
    batch(&mut h, &prompt, &[("first", "main", "x = 42")]);
    drive(&mut h, 1);
    let next = read_nth_prompt_created(&h, 1);
    pressure::finish(&mut h, next);
    let other = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    finish_test_agent_context_wait(&mut h, &other);
    select(&mut h, &other, "test/scheme");
    h.dispatch_prompt_for_agent(&other, PendingPrompt::user("try Scheme".into()))
        .expect("dispatch");
    let next = read_nth_prompt_created(&h, 2);
    batch(&mut h, &next, &[("missing", "main", "42")]);
    assert!(event_log_contains_any_source(
        &h,
        |e| matches!(e, Event::ProviderToolError(r) if r.call_id.as_str()=="missing" && r.message.contains("Scheme exec worker unavailable"))
    ));
    assert!(h.runtime_io.codemode.reset_notice(&cid).is_none());
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("back".into()))
        .expect("dispatch");
    let next = read_nth_prompt_created(&h, 4);
    assert_snippet(&mut h, &next, "x", "42");
    h.shutdown().expect("shutdown");
}
