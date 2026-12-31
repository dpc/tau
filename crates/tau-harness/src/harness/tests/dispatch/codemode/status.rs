use tau_proto::ToolUseStatus;

use super::*;

fn assert_control_display(h: &Harness, outer: &str, tool: &str, mode: &str, args: &str) {
    let [id] = nested_calls(h, outer, tool)
        .try_into()
        .expect("one control");
    let display = event_log_events(h)
        .into_iter()
        .find_map(|event| match event {
            Event::ToolResultDisplay(result) if result.call_id == id => result.display,
            _ => None,
        })
        .expect("accepted control row");
    assert_eq!(
        display.parent_call_id.as_ref().map(ToolCallId::as_str),
        Some(outer)
    );
    assert_eq!(display.mode, mode);
    assert_eq!(display.args, args);
    assert_eq!(display.status, ToolUseStatus::Success);
    assert_eq!(display.status_text, "ok");
    assert!(display.payload.is_none());
}

#[test]
fn exec_attention_uses_its_own_grant_and_emits_one_live_request() {
    for (mode, scheme) in [
        (Codemode::Hybrid, false),
        (Codemode::ExecOnly, false),
        (Codemode::ExecOnly, true),
    ] {
        for enabled in [true, false] {
            let td = TempDir::new().expect("state");
            let mut h = quiet_provider_harness(td.path()).expect("harness");
            enable_worker(&mut h, mode);
            h.install_internal_tool_handlers(crate::worker_builtins::builtin_handlers());
            let role = h
                .config
                .available_roles
                .get_mut(&h.config.selected_role)
                .expect("role");
            if enabled {
                role.enable_tools.push(ToolName::new("request_attention"));
                role.disable_tools.push(ToolName::new("status"));
            }
            let (signature, code) = if scheme {
                scheme::add_scheme(&mut h, false, false);
                let cid = ensure_test_user_agent(&mut h);
                scheme::select(&mut h, &cid, "test/scheme");
                (
                    "request_attention: (",
                    r#"(if (= (wait ((import-tool "functions" "request_attention") 'reason " Approve? ")) null) "continued" "unexpected result")"#,
                )
            } else {
                (
                    "request_attention(*, reason: str);",
                    "assert await tools.request_attention(reason=' Approve? ') is None\nprint('continued', end='')",
                )
            };
            let prompt = start_exec_prompt(&mut h, true);
            assert_eq!(
                prompt.system_prompt.contains(signature),
                enabled && mode == Codemode::Hybrid
            );
            assert!(
                prompt
                    .system_prompt
                    .contains("Prefer trailers over tool calls.")
            );
            assert_eq!(
                prompt
                    .system_prompt
                    .contains("A running snippet can call `request_attention`."),
                enabled
            );
            assert!(
                !prompt
                    .tools
                    .iter()
                    .any(|spec| spec.name.as_str() == "request_attention")
            );
            let live = connect_test_tool(&mut h, "attention-observer");
            let observer = crate::test_connection_id("attention-observer");
            h.runtime_io
                .bus
                .set_protocol_version(&observer, tau_proto::PROTOCOL_VERSION);
            h.complete_subscription(
                &observer,
                Vec::new(),
                vec![EventSelector::Exact(
                    tau_proto::EventName::AGENT_ATTENTION_REQUESTED,
                )],
            )
            .expect("subscribe");
            batch(&mut h, &prompt, &[("ask", "main", code)]);
            if enabled {
                assert_eq!(
                    snippet_result_for(&mut h, "ask").as_text(),
                    Some("continued")
                );
                assert_control_display(&h, "ask", "request_attention", "", "Approve?");
            } else {
                drive(&mut h, 1);
                assert!(event_log_contains_any_source(
                    &h,
                    |event| matches!(event, Event::ProviderToolError(error) if error.call_id.as_str() == "ask")
                ));
            }
            let requests = live
                .lock()
                .expect("events")
                .iter()
                .filter(|frame| {
                    matches!(
                        peel_inner_event(&frame.frame),
                        Some(Event::AgentAttentionRequested(r))
                            if r.agent_id == prompt.agent_id && r.reason == "Approve?"
                    )
                })
                .count();
            assert_eq!(requests, usize::from(enabled));
            h.shutdown().expect("shutdown");
        }
    }
}

#[test]
fn exec_status_is_advertised_and_reports_only_when_granted() {
    for mode in [Codemode::Hybrid, Codemode::ExecOnly] {
        for enabled in [true, false] {
            let td = TempDir::new().expect("state");
            let mut h = quiet_provider_harness(td.path()).expect("harness");
            enable_worker(&mut h, mode);
            h.install_internal_tool_handlers(crate::worker_builtins::builtin_handlers());
            let role = h
                .config
                .available_roles
                .get_mut(&h.config.selected_role)
                .expect("role");
            role.enable_tools.push(ToolName::new("request_attention"));
            if enabled {
                role.enable_tools.push(ToolName::new("status"));
            } else {
                role.enable_tools.retain(|name| name.as_str() != "status");
                role.disable_tools.push(ToolName::new("status"));
            }
            let prompt = start_exec_prompt(&mut h, true);
            assert_eq!(
                prompt
                    .system_prompt
                    .matches("Prefer trailers over tool calls.")
                    .count(),
                1,
                "{mode:?}: shared trailer preference"
            );
            assert_eq!(
                prompt
                    .system_prompt
                    .lines()
                    .any(|line| line.starts_with("status(*, state:")
                        && line.contains("description: str);")),
                enabled && mode == Codemode::Hybrid,
                "{mode:?}: sandbox signature"
            );
            for guidance in [
                "### Reporting work status",
                "The trailer can be the only commentary alongside a tool call",
                "Don't narrate routine plans, steps, or expected test failures.",
                "End silently if no reply or status change is needed.",
                "Stay `working` across tool calls, including `wait`. Before ending your turn, report `waiting`, `blocked`, or `done`.",
                "put a `done` trailer on its own line",
            ] {
                assert_eq!(
                    prompt.system_prompt.contains(guidance),
                    enabled,
                    "{mode:?}: {guidance}"
                );
            }
            assert!(
                !prompt
                    .tools
                    .iter()
                    .any(|spec| spec.name.as_str() == "status"),
                "{mode:?}: direct schema"
            );
            let live = connect_test_tool(&mut h, "status-observer");
            h.complete_subscription(
                &crate::test_connection_id("status-observer"),
                Vec::new(),
                vec![EventSelector::Exact(
                    tau_proto::EventName::AGENT_STATS_UPDATED,
                )],
            )
            .expect("subscribe to stats");

            batch(
                &mut h,
                &prompt,
                &[(
                    "report",
                    "main",
                    r"
assert await tools.status(state='working', description=' Checking the revision\u2063\u2063\x01 ') is None
print('continued', end='')
",
                )],
            );
            if enabled {
                assert_eq!(
                    snippet_result_for(&mut h, "report").as_text(),
                    Some("continued")
                );
                assert_control_display(&h, "report", "status", "working", "Checking the revision");
            } else {
                drive(&mut h, 1);
                assert!(event_log_contains_any_source(&h, |event| matches!(
                    event,
                    Event::ProviderToolError(error)
                        if error.call_id.as_str() == "report"
                            && error.message.contains("tool not enabled for this snippet")
                )));
            }
            assert_eq!(
                drain_stats_updated(&live).iter().any(|stats| {
                    stats.agent_id == prompt.agent_id
                        && stats.work_status.phase() == tau_proto::AgentWorkStatusPhase::Working
                        && stats.work_status.title() == Some("Checking the revision")
                }),
                enabled,
                "{mode:?}: work status update"
            );
            h.shutdown().expect("shutdown");
        }
    }
}

#[test]
fn exec_status_rejection_does_not_display_a_rejected_report() {
    let td = TempDir::new().expect("state");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    enable_worker(&mut h, Codemode::ExecOnly);
    h.install_internal_tool_handlers(crate::worker_builtins::builtin_handlers());
    let prompt = start_exec_prompt(&mut h, true);
    batch(
        &mut h,
        &prompt,
        &[(
            "rejected",
            "main",
            r#"
title = 'x' + 'é' * 79 + 'x'
assert await tools.status(state='waiting', description=' ' + title + ' ') is None
failure = await tools.status(state='done', description='é' * 81)
assert isinstance(failure, ToolError)
print(failure.message, end='')
"#,
        )],
    );
    let result = snippet_result_for(&mut h, "rejected");
    assert_eq!(
        result.as_text(),
        Some("status description must be at most 160 UTF-8 bytes")
    );
    let [accepted, rejected] = nested_calls(&h, "rejected", "status")
        .try_into()
        .expect("one accepted and one rejected report");
    let events = event_log_events(&h);
    let accepted = events
        .iter()
        .find_map(|event| match event {
            Event::ToolResultDisplay(result) if result.call_id == accepted => {
                result.display.as_ref()
            }
            _ => None,
        })
        .expect("bounded display for the accepted report");
    assert_eq!(accepted.args, format!("x{}…", "é".repeat(39)));
    assert_eq!(accepted.mode, "waiting");
    let error = events
        .iter()
        .find_map(|event| match event {
            Event::ToolError(error) if error.call_id == rejected => Some(error),
            _ => None,
        })
        .expect("canonical rejection");
    assert!(error.details.is_none());
    let display = error.display.as_ref().expect("nested error correlation");
    assert_eq!(display.status, ToolUseStatus::Error);
    assert_eq!(
        display.parent_call_id.as_ref().map(ToolCallId::as_str),
        Some("rejected")
    );
    assert!(display.args.is_empty());
    assert!(display.mode.is_empty());
    assert!(display.payload.is_none());
    let agent = h
        .agent_runtime
        .agent_registry
        .agents
        .get(&prompt.agent_id)
        .expect("agent");
    let current = &agent.turn.work_status;
    assert_eq!(current.phase(), tau_proto::AgentWorkStatusPhase::Waiting);
    assert_eq!(
        current.title(),
        Some(format!("x{}x", "é".repeat(79)).as_str())
    );
    h.shutdown().expect("shutdown");
}

#[test]
fn working_reminder_counts_foreground_exec_rounds_not_callbacks() {
    let td = TempDir::new().expect("state");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    enable_worker(&mut h, Codemode::ExecOnly);
    h.install_internal_tool_handlers(crate::worker_builtins::builtin_handlers());
    h.config
        .available_roles
        .get_mut(&h.config.selected_role)
        .expect("role")
        .enable_tools
        .push(ToolName::new("status"));
    connect_ready_configured_extension(&mut h, "fixture", "fixture", tau_proto::ClientKind::Tool);
    let owner = crate::test_connection_id("fixture");
    let mut work = shared_test_tool_spec("work");
    work.exec_signature = Some("() -> str".into());
    h.tool_routing.registry.register(&owner, work);
    let mut prompt = start_exec_prompt(&mut h, true);

    for (round, (id, calls, expected)) in [
        ("background", 1, 0),
        ("local", 0, 0),
        ("batch", 3, 0),
        ("second", 1, 0),
        ("third", 1, 1),
        ("fourth", 1, 1),
    ]
    .into_iter()
    .enumerate()
    {
        let code = format!("handles = [tools.work() for _ in range({calls})]\nlen(handles)");
        batch(&mut h, &prompt, &[(id, "main", &code)]);
        if id == "background" {
            h.process_background_deadlines_at(Instant::now() + Duration::from_secs(120));
        }
        for _ in 0..calls {
            callback(&mut h);
        }
        let children = nested_calls(&h, id, "work");
        assert_eq!(children.len(), calls);
        for child in children {
            h.handle_extension_event_inner(
                &owner,
                Event::ToolResultReported(final_tool_result(child.as_str(), "work", "ok")),
            )
            .expect("complete work");
        }
        drive(&mut h, 1);
        prompt = read_nth_prompt_created(&h, round + 1);
        assert_eq!(
            event_log_count(
                &h,
                |event| matches!(event, Event::AgentPromptSteered(p) if p.text == crate::harness::STATUS_REMINDER)
            ),
            expected,
            "{id}"
        );
    }
    h.shutdown().expect("shutdown");
}
