//! Verify startup grants against real timer and harness tool registrations.

use super::*;

#[test]
fn role_grants_control_coordination_tools_in_native_and_exec_catalogs() {
    let names = [
        "timer",
        "self_info",
        "agent_trace_export",
        "agent_trace_summary",
    ];
    for exec_only in [false, true] {
        let td = TempDir::new().expect("state");
        let config = td.path().join("config");
        std::fs::create_dir(&config).expect("config directory");
        std::fs::write(
            config.join("harness.yaml"),
            format!(
                r#"
codemode: {exec_only}
agents:
  role_groups:
    coordinator:
      roles:
        lead: {{}}
    support:
      roles:
        retrospector:
          enable_tools: [self_info]
          enable_tool_groups: [agent_tracing]
"#
            ),
        )
        .expect("write role config");
        let mut h = quiet_provider_with_tools(
            "s1",
            td.path(),
            tau_proto::SessionStartReason::Initial,
            crate::HarnessStorageMode::Durable,
            None,
            vec![crate::harness::InProcessTool {
                name: "std-utils",
                tool_prefix: None,
                runner: |r, w, _root| tau_ext_utils::run(r, w).map_err(|e| e.to_string()),
            }],
        )
        .expect("start with std-utils");
        if exec_only {
            for role in h.config.available_roles.values_mut() {
                role.enable_tools.push(ToolName::new("exec"));
            }
        }
        configure_main_role(&mut h, "engineer");
        let main = h.ensure_main_agent().expect("ensure").expect("main");
        for (index, (role, expected)) in [
            ("engineer", [false; 4]),
            ("lead", [true; 4]),
            ("retrospector", [false, true, true, true]),
        ]
        .into_iter()
        .enumerate()
        {
            let cid = if role == "engineer" {
                main.clone()
            } else {
                h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), role)
            };
            let outer = ToolCallId::new(format!("role-check-{role}"));
            h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("inspect tools".into()))
                .expect("dispatch prompt");
            let prompt = read_nth_prompt_created(&h, index);
            assert_eq!(prompt.tools.iter().any(|s| s.name == "exec"), exec_only);
            if exec_only {
                h.prompt_coordination
                    .prompt_runtime
                    .record_tool_call_prompt(outer.clone(), prompt.agent_prompt_id.clone());
            }
            for (name, granted) in names.into_iter().zip(expected) {
                assert_eq!(
                    prompt.tools.iter().any(|spec| spec.name == name),
                    granted && !exec_only,
                    "{role}: {name}"
                );
                if exec_only {
                    assert_eq!(
                        h.discover(&cid, &outer, name).contains(&format!("{name}(")),
                        granted,
                        "{role}: {name}"
                    );
                    assert_eq!(
                        h.exec_target(&cid, &outer, &ToolName::new(name)).is_ok(),
                        granted,
                        "{role}: {name}"
                    );
                }
            }
        }
        if !exec_only {
            for (index, granted) in [(0, false), (1, true)] {
                let prompt = read_nth_prompt_created(&h, index);
                let call_id = format!("timer-{index}");
                h.handle_provider_response_finished(provider_tool_response(
                    &prompt,
                    &call_id,
                    "timer",
                    CborValue::Map(vec![("action".into(), "list".into())]),
                ))
                .expect("submit timer call");
                if granted {
                    lock_loss::pump_until(&mut h, |h| {
                        event_log_contains_any_source(h, |event| {
                            matches!(
                                event, Event::ProviderToolResult(result)
                                    if result.call_id.as_str() == call_id
                            )
                        })
                    });
                } else {
                    assert!(event_log_contains_any_source(&h, |event| matches!(
                        event, Event::ProviderToolError(error)
                            if error.call_id.as_str() == call_id
                                && error.message.contains("not in the tool set")
                    )));
                }
            }
        }
        h.shutdown().expect("shutdown");
    }
}
