use super::*;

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
                    r#"(wait ((import-tool "functions" "request_attention") 'reason "Approve?"))"#,
                )
            } else {
                (
                    "request_attention(*, reason:",
                    "await tools.request_attention(reason='Approve?')",
                )
            };
            let prompt = start_exec_prompt(&mut h, true);
            assert_eq!(prompt.system_prompt.contains(signature), enabled);
            assert_eq!(
                prompt
                    .system_prompt
                    .contains("call `request_attention` in `exec`"),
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
                    Some("Attention requested.")
                );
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
                    .lines()
                    .any(|line| line.starts_with("status(*, state:")),
                enabled,
                "{mode:?}: sandbox signature"
            );
            assert_eq!(
                prompt.system_prompt.contains("### Reporting work status"),
                enabled,
                "{mode:?}: trailer guidance"
            );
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
                    "await tools.status(state='working', description='Checking the revision')",
                )],
            );
            if enabled {
                assert_eq!(
                    snippet_result_for(&mut h, "report").as_text(),
                    Some("Status reported.")
                );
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
