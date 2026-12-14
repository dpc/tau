use super::*;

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
                    "wait(tools.status(state='working', description='Checking the revision'))",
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
