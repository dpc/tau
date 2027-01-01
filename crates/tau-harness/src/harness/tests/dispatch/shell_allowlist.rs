//! Exercise shell policy projection through real declarations and fresh
//! previews.
use tau_config::settings::Codemode;

use super::*;

fn shell(name: &'static str, prefix: Option<&str>) -> crate::harness::InProcessTool {
    crate::harness::InProcessTool {
        name,
        tool_prefix: prefix.map(|p| tau_proto::ToolNamePrefix::parse(p).expect("prefix")),
        runner: if name == "shell-a" {
            |r, w, root| run_shell(r, w, root.join("srv/a"))
        } else {
            |r, w, root| run_shell(r, w, root.join("srv/b"))
        },
    }
}

fn run_shell(r: UnixStream, w: UnixStream, root: PathBuf) -> Result<(), String> {
    std::fs::create_dir_all(&root).expect("fixture cwd");
    tau_ext_shell::run_for_test_harness(r, w, root).map_err(|e| e.to_string())
}

fn boot(state: &Path, pair: bool) -> Harness {
    let tools = if pair {
        vec![shell("shell-a", Some("a")), shell("shell-b", Some("b"))]
    } else {
        vec![shell("shell-b", None)]
    };
    let mut h = quiet_provider_with_tools(
        "s1",
        state,
        tau_proto::SessionStartReason::Initial,
        crate::HarnessStorageMode::Durable,
        Some(Box::new(|h| {
            for entry in h
                .extensions
                .entries
                .values()
                .filter(|entry| entry.name.as_str().starts_with("shell-"))
            {
                let rules = if entry.name.as_str() == "shell-a" {
                    serde_json::json!([])
                } else {
                    serde_json::json!([{"command":"cargo *","workdir":"/project/**"}])
                };
                h.runtime_io
                    .bus
                    .send_to(
                        &entry.connection_id,
                        None,
                        HarnessOutputMessage::Configure(tau_proto::Configure {
                            instance_name: entry.name.clone(),
                            purpose: tau_proto::ConfigurePurpose::Runtime,
                            harness_protocol_version: Some(tau_proto::PROTOCOL_VERSION),
                            config: tau_proto::json_to_cbor(
                                &serde_json::json!({"shell":{"allowlist":rules}}),
                            ),
                            blob_limits: Default::default(),
                            tool_prefix: entry.tool_prefix.clone(),
                            state_dir: None,
                            secrets: Default::default(),
                            absent_optional_secrets: Default::default(),
                            settings_files: Default::default(),
                        }),
                    )
                    .expect("configure shell");
            }
        })),
        tools,
    )
    .expect("start harness");
    h.config.accepted_harness_settings.startup.codemode = Codemode::Disabled.into();
    let role = h.config.selected_role.clone();
    configure_main_role(&mut h, &role);
    if pair {
        h.config
            .available_roles
            .get_mut(&role)
            .expect("role")
            .enable_tool_tags
            .push(serde_json::from_str("\"shell:workdir\"").expect("workdir tag"));
    }
    h
}

fn dispatch(h: &mut Harness) -> AgentPromptCreated {
    let cid = h.ensure_main_agent().expect("ensure main").expect("main");
    lock_loss::pump_until(h, |h| h.agent_context_ready_for(&cid));
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("check".into()))
        .expect("dispatch");
    read_nth_prompt_created(h, 0)
}

pub(super) fn previews(h: &mut Harness) -> (String, String, Vec<String>) {
    let frames = connect_test_client(h, "preview", tau_proto::ClientKind::Ui);
    let id = crate::test_connection_id("preview");
    let role = h.config.selected_role.clone();
    h.send_rendered_system_prompt_result(
        &id,
        tau_proto::GetRenderedSystemPrompt {
            request_id: "system".into(),
            role: role.clone(),
        },
    );
    h.send_rendered_prompt_result(
        &id,
        tau_proto::GetRenderedPrompt {
            request_id: "prompt".into(),
            role: Some(role),
            enable_agents_md: true,
        },
    );
    lock_loss::pump_until(h, |h| {
        h.prompt_coordination
            .context_discovery
            .pending_rendered_prompts
            .is_empty()
    });
    let frames = frames.lock().expect("lock frames");
    let system = frames
        .iter()
        .find_map(|f| match &f.frame {
            HarnessOutputMessage::RenderedSystemPromptResult(r) => r.prompt.clone(),
            _ => None,
        })
        .expect("system preview");
    let prompt = frames
        .iter()
        .find_map(|f| match &f.frame {
            HarnessOutputMessage::RenderedPromptResult(r) => Some(r),
            _ => None,
        })
        .expect("prompt preview");
    let dirs = prompt
        .discovery_context
        .as_ref()
        .expect("discovery")
        .workdirs
        .iter()
        .map(|d| d.tool.clone())
        .collect();
    (system, prompt.prompt.clone().expect("full prompt"), dirs)
}

fn check(text: &str, aliases: &[&str], dirs: &[&str]) {
    assert_eq!(
        text.matches("### Shell workdirs").count(),
        usize::from(!dirs.is_empty()),
        "{text}"
    );
    assert_eq!(
        text.matches("### Shell command allowlist").count(),
        aliases.len(),
        "{text}"
    );
    for alias in aliases {
        let names = alias
            .split(", ")
            .map(|s| format!("`{s}`"))
            .collect::<Vec<_>>()
            .join(", ");
        let heading = format!("### Shell command allowlist ({names})");
        let body = text
            .split_once(&heading)
            .unwrap_or_else(|| panic!("{heading} missing in {text}"))
            .1
            .split("###")
            .next()
            .expect("section");
        assert!(
            body.contains(if alias.starts_with("a_") {
                "all shell commands are denied"
            } else {
                "cargo *"
            }),
            "{body}"
        );
    }
    assert_eq!(
        text.contains("all shell commands are denied"),
        aliases.iter().any(|a| a.starts_with("a_"))
    );
}

#[test]
fn prefixed_rules_follow_command_policy_independently_of_workdir() {
    for (case, aliases, dirs) in [
        (
            "both",
            &["a_bash", "b_bash"][..],
            &["a_workdir", "b_workdir"][..],
        ),
        (
            "chatgpt",
            &["a_exec_command", "b_exec_command"],
            &["a_workdir", "b_workdir"],
        ),
        ("group", &["b_bash"], &["b_workdir"]),
        ("cross", &["a_bash", "b_bash"], &["b_workdir"]),
        ("no commands", &[], &["a_workdir", "b_workdir"]),
    ] {
        let state = TempDir::new().expect("test state");
        let mut h = boot(state.path(), true);
        let policy = h
            .config
            .available_roles
            .get_mut(&h.config.selected_role)
            .expect("role");
        match case {
            "chatgpt" => h
                .provider_runtime
                .model_info
                .values_mut()
                .for_each(|m| m.tags.push(tau_proto::ModelTag::new("shell:chatgpt"))),
            "group" => policy
                .disable_tool_groups
                .push(tau_proto::ToolGroupName::new("a_shell")),
            "cross" => {
                policy.disable_tools.push(ToolName::new("a_workdir"));
                policy.prompt_override = Some("paths".into());
                h.prompt_coordination.context_discovery.system_prompt_templates.insert("paths".into(),
                    "{{#each agent_context.workdir}}path={{value.path}}\n{{/each}}{{#each prompt_sections.tools}}{{{content}}}\n{{/each}}".into());
            }
            "no commands" => policy
                .disable_tools
                .extend(["a_shell", "b_shell"].map(ToolName::new)),
            _ => {}
        }
        let prompt = dispatch(&mut h);
        let context = serde_json::to_string(&prompt.context).expect("context");
        assert!(context.contains("/srv/b"), "{context}");
        assert_eq!(
            context.contains("/srv/a"),
            dirs.contains(&"a_workdir"),
            "{case}: {context}"
        );
        let (system, full, tools) = previews(&mut h);
        assert_eq!(tools, dirs, "{case}");
        for text in [&prompt.system_prompt, &system, &full] {
            check(text, aliases, dirs);
            if case == "cross" {
                assert!(
                    text.contains("/srv/b") && !text.contains("/srv/a"),
                    "{text}"
                );
            }
        }
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn single_instance_aliases_follow_direct_and_exec_surfaces() {
    use Codemode::{Disabled, ExecOnly, Hybrid};
    for (mode, denied, dual, aliases) in [
        (Disabled, "workdir", false, &["bash"][..]),
        (Hybrid, "workdir", true, &["bash, exec_command"]),
        (ExecOnly, "", false, &["bash"]),
        (ExecOnly, "exec", false, &[]),
    ] {
        let state = TempDir::new().expect("test state");
        let mut h = boot(state.path(), false);
        h.config.accepted_harness_settings.startup.codemode = mode.into();
        h.install_internal_tool_handlers(Vec::new());
        let role = h
            .config
            .available_roles
            .get_mut(&h.config.selected_role)
            .expect("role");
        if mode != Disabled && denied != "exec" {
            role.enable_tools.push(ToolName::new("exec"));
        }
        if dual {
            role.enable_tools.push(ToolName::new("exec_command"));
        }
        if !denied.is_empty() {
            role.disable_tools.push(ToolName::new(denied));
        }
        let prompt = dispatch(&mut h);
        let (system, full, tools) = previews(&mut h);
        for text in [&prompt.system_prompt, &system, &full] {
            check(text, aliases, &[]);
        }
        if mode != ExecOnly {
            assert!(tools.is_empty());
        }
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn disconnect_removes_rules_without_redelivering_other_workdir() {
    let state = TempDir::new().expect("test state");
    let mut h = boot(state.path(), true);
    let first = dispatch(&mut h);
    let cid = first.agent_id.clone();
    h.handle_provider_response_finished(provider_text_response(
        &first.agent_prompt_id,
        cid.clone(),
        "done",
    ))
    .expect("finish prompt");
    let a = h
        .tool_routing
        .registry
        .resolve_provider("a_shell")
        .expect("shell-a")
        .connection_id
        .clone();
    h.handle_disconnect(&a);
    let (system, full, tools) = previews(&mut h);
    assert_eq!(tools, ["b_workdir"]);
    assert!(
        h.discovery_context_delta(&cid)
            .is_none_or(|d| d.workdirs.is_empty())
    );
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("again".into()))
        .expect("second dispatch");
    let next = read_nth_prompt_created(&h, 1);
    for text in [&next.system_prompt, &system, &full] {
        check(text, &["b_bash"], &["b_workdir"]);
    }
    assert_eq!(
        serde_json::to_string(&next.context)
            .expect("context")
            .matches("/srv/b")
            .count(),
        1
    );
    h.shutdown().expect("shutdown");
}

/// A frozen spec remains reachable directly, but the exec catalog checks
/// current registrations. Neither view can acquire another connection's rules.
#[test]
fn refresh_matches_live_catalog_against_frozen_shell_owner() {
    for mode in [Codemode::Disabled, Codemode::ExecOnly] {
        let state = TempDir::new().expect("test state");
        let mut h = boot(state.path(), false);
        h.config.accepted_harness_settings.startup.codemode = mode.into();
        h.install_internal_tool_handlers(Vec::new());
        if mode == Codemode::ExecOnly {
            h.config
                .available_roles
                .get_mut(&h.config.selected_role)
                .expect("role")
                .enable_tools
                .push(ToolName::new("exec"));
        }
        let mut prompt = dispatch(&mut h);
        assert!(
            prompt
                .system_prompt
                .contains("### Shell command allowlist (`bash`)")
        );
        let mut render = h
            .prepare_prompt_surface_for_preview(
                &h.config.selected_role,
                &prompt.agent_id,
                &prompt.model,
            )
            .expect("snapshot")
            .discovery_render;
        let registry = &mut h.tool_routing.registry;
        let original = registry.resolve_provider("shell").expect("shell").clone();
        assert!(registry.unregister(&original.connection_id, "shell"));
        // Force a discovery refresh both with no catalog entry and with
        // an identical signature registered on another connection.
        for replacement in [false, true] {
            if replacement {
                h.tool_routing.registry.register(
                    &crate::test_connection_id("replacement"),
                    original.tool.clone(),
                );
            }
            render.revision = render.revision.wrapping_add(1);
            h.refresh_undelivered_prompt_discovery(&mut prompt, &mut render)
                .expect("refresh");
            assert_eq!(
                prompt.system_prompt.contains("### Shell command allowlist"),
                mode == Codemode::Disabled
            );
        }
        h.shutdown().expect("shutdown");
    }
}
