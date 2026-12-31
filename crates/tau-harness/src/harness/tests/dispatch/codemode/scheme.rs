use super::*;

pub(super) fn add_scheme(h: &mut Harness, raw: bool, implicit_wait: bool) {
    h.config.accepted_harness_settings.startup.codemode =
        serde_json::from_value(serde_json::json!([
            {"model":"test/scheme","mode":"exclusive","interpreter":"scheme","implicit_wait":implicit_wait},
            {"mode":"hybrid"}
        ]))
        .expect("policy");
    let python = h.runtime_io.codemode.workers[&Interpreter::Python].clone();
    h.runtime_io.codemode.install_workers(
        &h.config.accepted_harness_settings.startup.codemode,
        &python.executable,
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

pub(super) fn select(h: &mut Harness, cid: &AgentId, model: &str) {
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
        add_scheme(&mut h, raw, false);
        let cid = ensure_test_user_agent(&mut h);
        select(&mut h, &cid, "test/scheme");
        batch(
            &mut h,
            &python,
            &[(
                "py",
                "main",
                "pending = tools.structured()\nprint('launched', end='')",
            )],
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
        assert!(!prompt.contains("structured: () -> dict"));
        assert!(!prompt.contains("Python") && !prompt.contains("tools.status("));
        select(&mut h, &cid, "test/model");
        let launch = r#"(define f (import-tool "functions" "structured"))
(define pending (f))
(slice (wait ((import-tool "functions" "tool") 'query "structured")) 0 (length (signature f)))"#;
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
        assert_snippet(&mut h, &next, "print(await pending, end='')", "python");
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn pressure_reselects_the_worker_for_each_successor() {
    let td = TempDir::new().expect("directory");
    let (mut h, python) = setup(td.path(), true);
    add_scheme(&mut h, false, false);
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
    assert_snippet(&mut h, &next, "print(40 + 3, end='')", "43");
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
    add_scheme(&mut h, false, false);
    h.runtime_io.codemode.workers.remove(&Interpreter::Scheme);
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
    assert_snippet(&mut h, &next, "print(x, end='')", "42");
    h.shutdown().expect("shutdown");
}

#[test]
fn implicit_wait_warns_once_across_vms_even_on_snippet_error() {
    let td = TempDir::new().expect("directory");
    let (mut h, python) = setup(td.path(), true);
    add_scheme(&mut h, false, true);
    let cid = ensure_test_user_agent(&mut h);
    pressure::finish(&mut h, python);
    select(&mut h, &cid, "test/scheme");
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("run".into()))
        .expect("dispatch");
    select(&mut h, &cid, "test/model");
    for (index, vm, read) in [
        (1, "main", "(print h) missing"),
        (
            2,
            "other",
            "(display h) (list (select (list h)) (get (wait h) 'message))",
        ),
    ] {
        let prompt = read_nth_prompt_created(&h, index);
        let code = format!(r#"(define h ((import-tool "functions" "structured"))) {read}"#);
        batch(&mut h, &prompt, &[(vm, vm, &code)]);
        for _ in 0..3 {
            callback(&mut h);
        }
        let [id]: [_; 1] = nested_calls(&h, vm, "structured")
            .try_into()
            .expect("one child");
        h.handle_extension_event_inner(
            &crate::test_connection_id("nested-owner"),
            Event::ToolResultReported(final_tool_result(id.as_str(), "structured", "value")),
        )
        .expect("complete");
        if index == 1 {
            drive(&mut h, 1);
            assert!(event_log_events(&h).iter().any(|event| matches!(event,
                Event::ProviderToolError(e) if e.call_id.as_str() == vm
                    && e.message.contains("Scheme waited implicitly")
                    && e.message.contains("value") && e.message.contains("missing")
            )));
        } else {
            assert_eq!(
                snippet_result_for(&mut h, vm).as_text(),
                Some("value[null,\"tool result already consumed\"]")
            );
        }
    }
    h.shutdown().expect("shutdown");
}

#[test]
fn implicit_wait_advisory_survives_media_rejection() {
    let td = TempDir::new().expect("directory");
    let (mut h, python) = images::fixture(td.path(), false, true);
    add_scheme(&mut h, false, true);
    let cid = ensure_test_user_agent(&mut h);
    pressure::finish(&mut h, python);
    let reader = crate::test_connection_id("reader");
    let mut spec = shared_test_tool_spec("structured");
    spec.exec_signature = Some("() -> dict".into());
    h.tool_routing.registry.register(&reader, spec);
    select(&mut h, &cid, "test/scheme");
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("run".into()))
        .expect("dispatch");
    let prompt = read_nth_prompt_created(&h, 1);
    batch(
        &mut h,
        &prompt,
        &[(
            "outer",
            "main",
            r#"(print-image "valid") ((import-tool "functions" "structured"))"#,
        )],
    );
    callback(&mut h);
    images::report(&mut h, false);
    for _ in 0..3 {
        callback(&mut h);
    }
    let id = nested_calls(&h, "outer", "structured")
        .pop()
        .expect("child");
    select(&mut h, &cid, "test/model");
    h.handle_extension_event_inner(
        &reader,
        Event::ToolResultReported(final_tool_result(id.as_str(), "structured", "ok")),
    )
    .expect("complete");
    drive(&mut h, 1);
    assert!(event_log_events(&h).iter().any(|event| matches!(event,
        Event::ProviderToolError(e) if e.call_id.as_str() == "outer"
            && e.message.starts_with("exec media omitted")
            && !e.message.contains("Scheme waited implicitly")
            && e.details.as_ref().and_then(|details| details.as_text())
                .is_some_and(|text| text.matches("Scheme waited implicitly").count() == 1)
    )));
    h.shutdown().expect("shutdown");
}

#[test]
fn integer_handle_worker_in_python_slot_cannot_launch_tools() {
    let td = TempDir::new().expect("test directory");
    let (mut h, prompt) = setup(td.path(), true);
    // Scheme still issues the "call" operation used by old Python workers.
    // If either is installed as the Python worker, reject that callback
    // before a side effect could start and its caller await an integer.
    add_scheme(&mut h, false, false);
    let workers = &mut h.runtime_io.codemode.workers;
    workers.insert(Interpreter::Python, workers[&Interpreter::Scheme].clone());
    let launch = r#"(define f (import-tool "functions" "structured")) (f)"#;
    batch(&mut h, &prompt, &[("outer", "main", launch)]);
    drive(&mut h, 1);
    assert!(nested_calls(&h, "outer", "structured").is_empty());
    assert!(event_log_contains_any_source(
        &h,
        |e| matches!(e, Event::ProviderToolError(r) if r.call_id.as_str()=="outer" && r.message.contains("VM retired"))
    ));
    h.shutdown().expect("shutdown");
}

#[test]
fn scheme_neither_offers_nor_accepts_python_monitors() {
    for raw in [false, true] {
        let td = TempDir::new().expect("directory");
        let (mut h, python) = setup(td.path(), true);
        add_scheme(&mut h, raw, false);
        let cid = ensure_test_user_agent(&mut h);
        select(&mut h, &cid, "test/scheme");
        pressure::finish(&mut h, python);
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("continue".into()))
            .expect("dispatch");
        let scheme = read_nth_prompt_created(&h, 1);
        let spec = scheme
            .tools
            .iter()
            .find(|spec| spec.name.as_str() == "exec")
            .expect("exec");
        assert!(
            !spec
                .description
                .as_deref()
                .expect("description")
                .contains("monitor")
        );
        assert!(
            spec.parameters
                .as_ref()
                .is_none_or(|p| p["properties"].get("monitor").is_none())
        );
        let mut response = provider_tool_response(
            &scheme,
            "denied",
            "exec",
            tau_proto::json_to_cbor(&serde_json::json!({"code":"42","monitor":true})),
        );
        if raw {
            let ContextItem::ToolCall(call) = &mut response.output_items[0] else {
                unreachable!()
            };
            call.tool_type = tau_proto::ToolType::Custom;
            call.arguments = CborValue::Text("; tau: {\"monitor\":true}\n42".into());
        }
        h.handle_provider_response_finished(response)
            .expect("dispatch");
        assert!(event_log_contains_any_source(&h, |event| matches!(event,
            Event::ProviderToolError(error) if error.call_id.as_str() == "denied" && error.message.contains("monitor")
        )));
        assert!(h.tool_routing.tool_runtime.output.lanes.is_empty());
        h.shutdown().expect("shutdown");
    }
}

fn scheme_fixture(path: &std::path::Path) -> (Harness, AgentId) {
    let (mut h, python) = setup(path, true);
    add_scheme(&mut h, false, true);
    let cid = ensure_test_user_agent(&mut h);
    pressure::finish(&mut h, python);
    select(&mut h, &cid, "test/scheme");
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("run".into()))
        .expect("dispatch");
    (h, cid)
}

fn complete_structured(h: &mut Harness, id: &ToolCallId, value: &str) {
    h.handle_extension_event_inner(
        &crate::test_connection_id("nested-owner"),
        Event::ToolResultReported(final_tool_result(id.as_str(), "structured", value)),
    )
    .expect("complete");
}

#[test]
fn interrupted_group_preserves_results() {
    check_interrupted("(wait (list a b))", "(wait a b)", r#"["A","B"]"#, false);
}

#[test]
fn interrupted_first_read_does_not_warn() {
    check_interrupted("(display b)", "(wait a)", "A", false);
}

#[test]
fn interrupted_after_conversion_defers_warning_to_next_scheme_outcome() {
    for (read, resume, expected, warn) in [
        (
            "(display a) (display b)",
            "(get (wait a) 'message)",
            "tool result already consumed",
            true,
        ),
        ("(display a) (display b)", "a", "A", true),
    ] {
        check_interrupted(read, resume, expected, warn);
    }
}

fn cancel_during_read(path: &std::path::Path, read: &str) -> (Harness, AgentId) {
    let (mut h, cid) = scheme_fixture(path);
    let prompt = read_nth_prompt_created(&h, 1);
    let source = format!(
        r#"(define f (import-tool "functions" "structured"))
            (define a (f)) (define b (f)) {read}"#
    );
    batch(&mut h, &prompt, &[("active", "main", &source)]);
    for _ in 0..4 {
        callback(&mut h);
    } // import, calls, first read
    let [a, b]: [_; 2] = nested_calls(&h, "active", "structured")
        .try_into()
        .expect("two children");
    complete_structured(&mut h, &a, "A");
    if read != "(display b)" {
        callback(&mut h);
    }
    h.publish_tool_cancel_request_for(&cid, None, "active".into())
        .expect("cancel");
    h.process_tool_cancellation_deadlines(Instant::now());
    drive(&mut h, 1);
    assert!(event_log_contains_any_source(&h, |e| matches!(e,
        Event::ToolCancelled(r) if r.call_id.as_str()=="active" &&
          !r.output.as_deref().unwrap_or_default().contains("Scheme waited implicitly")
    )));
    complete_structured(&mut h, &b, "B");
    (h, cid)
}

fn check_interrupted(read: &str, resume: &str, expected: &str, warn: bool) {
    let td = TempDir::new().expect("directory");
    let (mut h, _) = cancel_during_read(td.path(), read);
    let prompt = read_nth_prompt_created(&h, 2);
    let later = if read == "(display b)" { "b" } else { "42" };
    batch(
        &mut h,
        &prompt,
        &[("resume", "main", resume), ("later", "main", later)],
    );
    let result = snippet_result_for(&mut h, "resume");
    let text = result.as_text().expect("text");
    assert!(text.ends_with(expected), "{read}: {text}");
    assert_eq!(text.contains("Scheme waited implicitly"), warn, "{text}");
    let later_result = snippet_result_for(&mut h, "later");
    assert_eq!(
        later_result
            .as_text()
            .expect("text")
            .contains("Scheme waited implicitly"),
        later == "b"
    );
    h.shutdown().expect("shutdown");
}

#[test]
fn invalid_group_leaves_prefix_available_for_duplicate_wait() {
    let td = TempDir::new().expect("directory");
    let (mut h, _) = scheme_fixture(td.path());
    let prompt = read_nth_prompt_created(&h, 1);
    batch(
        &mut h,
        &prompt,
        &[(
            "group",
            "main",
            r#"
        (define a ((import-tool "functions" "structured")))
        (define err (try (wait a 999) (lambda (e) e)))
        (define rs (wait (list a a)))
        (list err (get rs 0) (get (get rs 1) 'message) (select (list a)))"#,
        )],
    );
    for _ in 0..3 {
        callback(&mut h);
    }
    let [id]: [_; 1] = nested_calls(&h, "group", "structured")
        .try_into()
        .expect("child");
    complete_structured(&mut h, &id, "A");
    assert_eq!(
        snippet_result_for(&mut h, "group").as_text(),
        Some(r#"["unknown tool handle 999","A","tool result already consumed",null]"#)
    );
    h.shutdown().expect("shutdown");
}

#[test]
fn deferred_warning_belongs_to_one_loaded_agent_and_only_scheme() {
    for retire in [false, true] {
        let td = TempDir::new().expect("directory");
        let (mut h, cid) = cancel_during_read(td.path(), "(display a) (display b)");
        let next = read_nth_prompt_created(&h, 2);
        pressure::finish(&mut h, next);
        select(&mut h, &cid, "test/model");
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("Python".into()))
            .expect("dispatch");
        let next = read_nth_prompt_created(&h, 3);
        batch(&mut h, &next, &[("python", "main", "print(42, end='')")]);
        assert_eq!(snippet_result_for(&mut h, "python").as_text(), Some("42"));
        let next = read_nth_prompt_created(&h, 4);
        pressure::finish(&mut h, next);

        let other = h.create_durable_user_agent(
            h.session_runtime.current_session_id.clone(),
            &h.config.selected_role.clone(),
        );
        finish_test_agent_context_wait(&mut h, &other);
        select(&mut h, &other, "test/scheme");
        h.dispatch_prompt_for_agent(&other, PendingPrompt::user("other".into()))
            .expect("dispatch");
        let next = read_nth_prompt_created(&h, 5);
        batch(&mut h, &next, &[("other", "main", "42")]);
        assert_eq!(snippet_result_for(&mut h, "other").as_text(), Some("42"));
        let next = read_nth_prompt_created(&h, 6);
        pressure::finish(&mut h, next);

        if retire {
            h.runtime_io.codemode.retire_agent(&cid);
        }
        select(&mut h, &cid, "test/scheme");
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("Scheme".into()))
            .expect("dispatch");
        let next = read_nth_prompt_created(&h, 7);
        batch(&mut h, &next, &[("back", "main", "42")]);
        let result = snippet_result_for(&mut h, "back");
        assert_eq!(
            result
                .as_text()
                .expect("text")
                .contains("Scheme waited implicitly"),
            !retire
        );
        h.shutdown().expect("shutdown");
    }
}
