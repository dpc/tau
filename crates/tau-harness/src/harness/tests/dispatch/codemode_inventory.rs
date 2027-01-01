//! Compare provider definitions with the catalog and binding of a frozen
//! exec-only prompt. No Python worker is needed to resolve a call.

use std::collections::{BTreeSet, HashMap};

use tau_config::settings::{Codemode, ShellToolStyle};
use tau_proto::ToolGroupName;

use super::*;

// Remove each exception when its adapter lands. Keep this independent of
// exec_signature and the routing allowlist so omissions fail the test.
const DIRECT_ONLY: &[&str] = &["agent_compact", "compact", "shutdown", "wait"];

fn install_inventory(h: &mut Harness, mode: Codemode) {
    h.config.accepted_harness_settings.startup.codemode = mode.into();
    h.install_internal_tool_handlers(Vec::new());
    // The downstream crate links the non-test harness. Import its real
    // registrations across that boundary via the shared protocol types.
    for handler in tau_harness_tools::builtin_handlers() {
        for spec in handler.tool_specs() {
            if handler.hide_from_model(&spec.name) {
                h.tool_routing
                    .hidden_internal_tools
                    .insert(spec.name.clone());
            }
            h.tool_routing.registry.register_internal_with_metadata(
                crate::harness::harness_connection_id(),
                tau_core::ToolRegistration {
                    tool_group: handler.tool_group(&spec.name),
                    prompt_fragment: handler.tool_prompt_fragment(&spec.name),
                    tool: spec,
                },
            );
        }
    }
}

fn inventory_agent(h: &mut Harness, style: ShellToolStyle, main: bool) -> tau_proto::AgentId {
    // A scoped alternative pins the chosen generic fallback to its connection.
    let mut scoped = shared_test_tool_spec("other_workdir");
    scoped.model_visible_name = Some(ToolName::new("workdir"));
    scoped.provider_scope = Some(tau_proto::ProviderName::new("other"));
    h.tool_routing
        .registry
        .register(&crate::test_connection_id("other"), scoped);
    h.config.tool_policy.default_shell_tool_style = Some(style);
    h.config.tool_policy.canonical_main_only = vec![
        ToolName::new("gpt_shell"),
        ToolName::new("agent_trace_export"),
    ];
    let role = h.config.selected_role.clone();
    let policy = h.config.available_roles.get_mut(&role).expect("role");
    // Let the model style select editing. Skip the test-only echo tool.
    policy.enable_tools.extend(
        h.tool_routing
            .registry
            .all_tools()
            .into_iter()
            .filter(|s| {
                !matches!(
                    s.name.as_str(),
                    "edit"
                        | "write"
                        | "replace"
                        | "apply_patch"
                        | "echo"
                        | "agent_start"
                        | "agent_watch"
                )
            })
            .map(|s| s.model_visible_name.as_ref().unwrap_or(&s.name).clone()),
    );
    policy.disable_tool_groups.push(ToolGroupName::new("agent"));
    if main {
        policy.enable_tool_groups.push(ToolGroupName::new("agent"));
    }
    if !main {
        let denied = ["skill", "dir_lock"].map(ToolName::new);
        policy.enable_tools.retain(|name| !denied.contains(name));
        policy.disable_tools.extend(denied);
    }
    policy.prompt_fragments.push(tau_config::settings::RolePromptFragment {
        section:None,name:"test.capability".into(),priority:tau_proto::PromptPriority::new(900),
        text:r#"{{#if (regex_match capabilities.tools.exec_catalog "(?m)^agent_start[(]")}}Delegation available.{{/if}}"#.into(),
    });
    configure_main_role(h, &role);
    let parent = h.ensure_main_agent().expect("ensure").expect("main");
    let cid = if main {
        parent
    } else {
        // A non-tool extension query deliberately suppresses the catalog.
        let call = tau_proto::ToolCallId::new("child-start");
        h.tool_routing
            .tool_runtime
            .tool_agents
            .insert(call.clone(), parent.clone());
        let pending = h
            .prepare_start_agent_request(
                crate::harness::harness_connection_id(),
                tau_proto::StartAgentRequest {
                    query_id: "inventory".into(),
                    instruction: String::new(),
                    role: Some(role.clone()),
                    tool_call_id: Some(call),
                    trusted_internal_spans: vec![],
                    input_stats: Default::default(),
                    task_name: None,
                    parent_agent: Some(parent),
                },
            )
            .expect("prepare")
            .expect("child");
        let child = pending.cid.clone();
        h.start_agent_request_inner(pending, false, None, None, None)
            .expect("start");
        child
    };
    lock_loss::pump_until(h, |h| h.agent_context_ready_for(&cid));
    cid
}

fn assert_live_authority(h: &mut Harness, cid: &tau_proto::AgentId, outer: &tau_proto::ToolCallId) {
    let read = ToolName::new("read");
    let policy = h
        .config
        .available_roles
        .get_mut(&h.config.selected_role)
        .expect("role");
    policy.required_tools.clear();
    policy.enable_tools.retain(|name| name != &read);
    policy.disable_tools.push(read.clone());
    policy
        .enable_tool_groups
        .retain(|group| group.as_str() != "agent");
    for name in ["agent_start", "agent_watch"] {
        assert!(h.exec_target(cid, outer, &ToolName::new(name)).is_err());
        assert!(
            !h.discover(cid, outer, &format!("={name}"))
                .contains(&format!("{name}("))
        );
    }
    assert!(
        h.discover(cid, outer, "agent_discovery")
            .contains("agent_list(")
    );
    assert!(h.exec_target(cid, outer, &read).is_err());
    assert!(
        !h.discover(cid, outer, "read")
            .lines()
            .any(|line| line.starts_with("read("))
    );
    let registry = &mut h.tool_routing.registry;
    let provider = registry.resolve_provider("workdir").expect("shell").clone();
    assert!(registry.unregister(&provider.connection_id, "workdir"));
    registry.register(&crate::test_connection_id("replacement"), provider.tool);
    assert!(!h.discover(cid, outer, "workdir").contains("workdir("));
    assert_eq!(
        h.exec_target(cid, outer, &ToolName::new("workdir")).err(),
        Some("tool backing changed")
    );
}

#[test]
fn exec_inventory_matches_granted_direct_backings() {
    let mut gaps = BTreeSet::new();
    for (style, main) in [
        (ShellToolStyle::Codex, true),
        (ShellToolStyle::Replace, true),
        (ShellToolStyle::Replace, false),
    ] {
        let state = TempDir::new().expect("test state");
        let mut h =
            lock_loss::boot_locking_shell(state.path(), tau_proto::SessionStartReason::Initial);
        install_inventory(&mut h, Codemode::Disabled);
        connect_ready_configured_extension(&mut h, "family", "family", tau_proto::ClientKind::Tool);
        for (name, group) in [
            ("generate_image", None),
            ("papercut_read", Some("papercut_history")),
        ] {
            let mut spec = shared_test_tool_spec(name);
            spec.exec_signature = Some("() -> str".into());
            h.tool_routing.registry.register_with_prompt_fragment(
                &crate::test_connection_id("family"),
                tau_core::ToolRegistration {
                    tool: spec,
                    tool_group: group.map(|group| tau_proto::ToolGroup {
                        name: ToolGroupName::new(group),
                        prompt_fragment: None,
                    }),
                    prompt_fragment: None,
                },
            );
        }
        enable_remote_compaction_for_test_model(&mut h);
        let model = tau_proto::ModelId::from("test/model");
        h.provider_runtime
            .model_info
            .get_mut(&model)
            .expect("model")
            .supported_tool_types
            .push(tau_proto::ToolType::Custom);
        let role = h.config.selected_role.clone();
        let cid = inventory_agent(&mut h, style, main);
        let (definitions, _) = h
            .prepare_tool_surface_for_dispatch(&role, &cid, &model)
            .expect("direct");
        let patch = definitions
            .iter()
            .find(|d| d.name.as_str() == "apply_patch");
        assert_eq!(patch.is_some(), style == ShellToolStyle::Codex);
        if let Some(patch) = patch {
            assert_eq!(patch.tool_type, tau_proto::ToolType::Custom);
            assert!(matches!(
                patch.format,
                Some(tau_proto::ToolFormat::Grammar {
                    syntax: tau_proto::ToolGrammarSyntax::Lark,
                    ..
                })
            ));
        }
        let direct: HashMap<_, _> = definitions
            .into_iter()
            .map(|d| {
                (
                    d.model_visible_name.unwrap_or_else(|| d.name.clone()),
                    d.name,
                )
            })
            .collect();
        assert_eq!(direct.contains_key("exec_command"), main, "{direct:?}");
        assert_eq!(direct.contains_key("skill"), main, "{direct:?}");
        assert_eq!(direct.contains_key("dir_lock"), main);
        assert_eq!(direct.contains_key("agent_start"), main);
        assert_eq!(direct.contains_key("agent_watch"), main);
        assert!(direct.contains_key("agent_list"));
        assert!(direct.contains_key("message"));
        assert_eq!(direct["read"].as_str(), "read_text");
        assert_eq!(
            direct.contains_key("write"),
            style == ShellToolStyle::Replace
        );
        assert_eq!(direct["workdir"].as_str(), "workdir");
        assert!(!direct.contains_key("status") && !direct.contains_key("request_attention"));
        assert_eq!(
            direct.get("edit").map(ToolName::as_str),
            (style == ShellToolStyle::Replace).then_some("replace"),
            "{direct:?}"
        );
        install_inventory(&mut h, Codemode::ExecOnly);
        h.config
            .available_roles
            .get_mut(&role)
            .expect("role")
            .enable_tools
            .push(ToolName::new("exec"));
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("inventory".into()))
            .expect("dispatch");
        let prompt = read_nth_prompt_created(&h, 0);
        assert_eq!(
            prompt
                .tools
                .iter()
                .map(|spec| spec.name.as_str())
                .collect::<std::collections::BTreeSet<_>>(),
            BTreeSet::from(["agent_compact", "compact", "exec", "shutdown", "wait"])
        );
        assert!(prompt.system_prompt.contains("Use native `wait`"));
        assert_eq!(prompt.system_prompt.contains("For child replies"), main);
        assert_eq!(prompt.system_prompt.contains("Delegation available."), main);
        assert!(!prompt.system_prompt.contains("agent_start("));
        let outer = tau_proto::ToolCallId::from("inventory");
        h.prompt_coordination
            .prompt_runtime
            .record_tool_call_prompt(outer.clone(), prompt.agent_prompt_id.clone());
        for name in ["exec", "message_release", "message_reject"] {
            assert!(
                h.exec_target(&cid, &outer, &ToolName::new(name)).is_err(),
                "{name}"
            );
        }
        if !main {
            for name in [
                "skill",
                "agent_start",
                "agent_watch",
                "dir_lock",
                "exec_command",
                "gpt_shell",
                "agent_trace_export",
                "agent_trace_summary",
            ] {
                assert!(
                    h.exec_target(&cid, &outer, &ToolName::new(name)).is_err(),
                    "{name}"
                );
            }
        }
        let status = ToolName::new("status");
        let status_target = h.exec_target(&cid, &outer, &status).expect("nested status");
        let attention = ToolName::new("request_attention");
        let attention_target = h
            .exec_target(&cid, &outer, &attention)
            .expect("nested attention");
        let mut expected = vec![
            status_target.signature(&h, &status),
            attention_target.signature(&h, &attention),
        ];
        // Rebuilding the same effective catalog once per tool can time
        // out under load. Validate all the required names in one pass.
        h.config
            .available_roles
            .get_mut(&role)
            .expect("role")
            .required_tools = direct.keys().cloned().collect();
        h.validate_required_tools_for_role_model(&role, Some(&model))
            .expect("all direct tools available");
        for (visible, backing) in direct {
            let supported = !DIRECT_ONLY.contains(&backing.as_str());
            let target = h.exec_target(&cid, &outer, &visible);
            assert_eq!(target.is_ok(), supported, "{visible}");
            if let Ok(target) = target {
                let spec = h
                    .frozen_tool_spec_for_prompt(&visible, &prompt.agent_prompt_id)
                    .expect("frozen");
                assert_eq!(spec.name, backing);
                expected.push(target.signature(&h, &visible));
                if visible != backing {
                    assert!(h.exec_target(&cid, &outer, &backing).is_err());
                }
            } else {
                gaps.insert(backing.to_string());
            }
        }
        expected.sort();
        let catalog = prompt
            .system_prompt
            .split_once("### Python functions inside `exec`")
            .expect("exec catalog")
            .1;
        assert!(!prompt.system_prompt.contains("Shell: use"));
        let warning = "Nonzero exit isn't a `ToolError`; check `shell_process_facts.exit_code`.";
        assert_eq!(catalog.matches(warning).count(), 1);
        let message = catalog
            .lines()
            .find(|line| line.starts_with("message("))
            .expect("message catalog entry");
        assert!(message.contains("recipient_id:") && !message.contains("delivery_delay"));
        let mut actual = Vec::new();
        let mut families = None;
        for line in catalog
            .split_once("```\n")
            .expect("catalog")
            .1
            .split_once("\n```")
            .expect("end")
            .0
            .lines()
        {
            if let Some(list) = line.strip_prefix("More families: ") {
                families = Some(list);
            } else if let Some((alias @ ("shell" | "exec_command"), _)) = line.split_once('(') {
                assert!(line.contains("output_retention: {...}"), "{line}");
                assert!(
                    !line.contains("; update:") && !line.contains("saved:"),
                    "{line}"
                );
                assert_eq!(
                    line.ends_with(warning),
                    alias == if main { "exec_command" } else { "shell" },
                    "{line}"
                );
                let exact = h.discover(&cid, &outer, &format!("={alias}"));
                let signature = exact
                    .lines()
                    .find(|line| line.starts_with(alias))
                    .expect(&exact);
                for field in [
                    "rendered_bytes_omitted:",
                    "retained_rendered_bytes:",
                    "; update:",
                    "omitted_bytes:",
                    "call_id:",
                ] {
                    assert!(signature.contains(field), "{signature}");
                }
                actual.push(signature.to_owned());
            } else if !line.starts_with("tool(") && !line.starts_with("For native message") {
                actual.push(line.to_owned());
            }
        }
        let families = families.expect("families").split(", ").collect::<Vec<_>>();
        for group in [
            "work_status",
            "papercut_history",
            "media",
            "agent_discovery",
        ] {
            assert!(families.contains(&group), "{families:?}");
        }
        assert_eq!(families.contains(&"agent"), main, "{families:?}");
        assert_eq!(families.contains(&"agent_tracing"), main, "{families:?}");
        for group in ["self", "generate", "papercuts"] {
            assert!(!families.contains(&group), "{families:?}");
        }
        for group in families {
            let discovered = h.discover(&cid, &outer, group);
            let tools: &[&str] = match group {
                "work_status" => &["status(", "request_attention("],
                "papercut_history" => &["papercut_read("],
                "media" => &["generate_image("],
                "agent" => &["agent_start(", "agent_watch("],
                "agent_discovery" => &["agent_list("],
                "agent_tracing" => &["agent_trace_export(", "agent_trace_summary("],
                _ => &[],
            };
            for tool in tools {
                assert!(
                    discovered.lines().any(|line| line.starts_with(tool)),
                    "{discovered}"
                );
            }
            actual.extend(
                discovered
                    .lines()
                    .filter(|line| line.split_once("(").is_some_and(|(n, _)| !n.contains(" ")))
                    .map(str::to_owned),
            );
        }
        actual.sort();
        assert_eq!(actual, expected, "catalog mismatch: {main} {style:?}");
        assert_live_authority(&mut h, &cid, &outer);
        h.shutdown().expect("shutdown");
    }
    assert_eq!(gaps, DIRECT_ONLY.iter().map(|s| s.to_string()).collect());
}

/// Real built-in fragments, including the hidden status tool, must agree with
/// the nested aliases on a Scheme-only function route.
#[test]
fn scheme_prompt_uses_granted_shell_alias_and_status() {
    for (alias, argument) in [("shell", "command"), ("exec_command", "cmd")] {
        let state = TempDir::new().expect("test state");
        let mut h =
            lock_loss::boot_locking_shell(state.path(), tau_proto::SessionStartReason::Initial);
        install_inventory(&mut h, Codemode::ExecOnly);
        h.config.accepted_harness_settings.startup.codemode =
            serde_json::from_value(serde_json::json!([
                {"mode":"exclusive","interpreter":"scheme"}
            ]))
            .expect("policy");
        let cid = inventory_agent(&mut h, ShellToolStyle::Replace, true);
        if alias == "exec_command" {
            let role = h
                .config
                .available_roles
                .get_mut(&h.config.selected_role)
                .expect("role");
            role.enable_tools.retain(|name| name.as_str() != "shell");
            role.disable_tools.push(ToolName::new("shell"));
        }
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("inventory".into()))
            .expect("dispatch");
        let prompt = read_nth_prompt_created(&h, 0);
        let text = &prompt.system_prompt;
        assert!(
            text.contains(&format!(r#"(import-tool "functions" "{alias}")"#)),
            "missing Scheme example for {alias}"
        );
        assert!(text.contains(&format!("(run '{argument} ")));
        assert!(!text.contains("status: ("));
        assert!(text.contains("A trailer can be your only text alongside a tool call"));
        assert!(!text.contains(r#"(import-tool "functions" "status")"#));
        assert!(!text.contains("request_attention: ("));
        assert!(text.contains("dir_lock: ("));
        assert!(!text.contains("Python") && !text.contains("tools.status("));
        assert!(!text.contains("asyncio.gather("));
        h.shutdown().expect("shutdown");
    }
}

/// Function-only routes (including small local models) see one coherent set
/// of native definitions, nested signatures and examples in the same request.
#[test]
fn function_prompt_matches_mode_and_grants() {
    use Codemode::{Disabled, ExecOnly, Hybrid};
    for (mode, denied) in [
        (Disabled, &[][..]),
        (
            Disabled,
            &["cancel", "read", "grep", "find", "workdir", "dir_lock"],
        ),
        (Disabled, &["status", "dir_lock", "shell", "exec_command"]),
        (Hybrid, &[]),
        (ExecOnly, &[]),
        (Hybrid, &["exec"]),
        (ExecOnly, &["exec"]),
        (Hybrid, &["status"]),
        (Hybrid, &["dir_lock", "shell", "exec_command"]),
        (ExecOnly, &["dir_lock", "cancel", "skill"]),
        (ExecOnly, &["shell", "edit"]),
        (ExecOnly, &["status", "shell", "exec_command"]),
    ] {
        let state = TempDir::new().expect("test state");
        let mut h =
            lock_loss::boot_locking_shell(state.path(), tau_proto::SessionStartReason::Initial);
        install_inventory(&mut h, mode);
        let cid = inventory_agent(&mut h, ShellToolStyle::Replace, true);
        let policy = h
            .config
            .available_roles
            .get_mut(&h.config.selected_role)
            .expect("role");
        policy
            .enable_tools
            .retain(|name| !denied.contains(&name.as_str()));
        policy
            .disable_tools
            .extend(denied.iter().copied().map(ToolName::new));
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("inventory".into()))
            .expect("dispatch");
        let prompt = read_nth_prompt_created(&h, 0);
        let direct = |name: &str| {
            prompt.tools.iter().find(|tool| {
                tool.model_visible_name
                    .as_ref()
                    .unwrap_or(&tool.name)
                    .as_str()
                    == name
            })
        };
        let text = &prompt.system_prompt;
        let nested = |name: &str| {
            text.lines()
                .any(|line| line.starts_with(&format!("{name}(")))
        };
        let native = mode != ExecOnly;
        let python = mode != Disabled && !denied.contains(&"exec");
        let status = !denied.contains(&"status");
        let case = format!("{mode:?}, denied {denied:?}");
        assert_eq!(direct("exec").is_some(), python, "{case}");
        if let Some(exec) = direct("exec") {
            assert_eq!(exec.tool_type, tau_proto::ToolType::Function);
            assert_eq!(
                exec.parameters.as_ref().expect("schema")["required"],
                serde_json::json!(["code"])
            );
        }
        assert!(direct("shell_command").is_none() && !nested("shell_command"));
        for name in [
            "cancel",
            "grep",
            "find",
            "read",
            "workdir",
            "edit",
            "shell",
            "exec_command",
            "dir_lock",
            "agent_start",
            "skill",
        ] {
            let granted = !denied.contains(&name);
            assert_eq!(
                direct(name).is_some(),
                native && granted,
                "{case}: direct {name}"
            );
            assert_eq!(
                nested(name),
                python && granted && (native || name != "agent_start"),
                "{case}: nested {name}"
            );
        }
        for name in ["shell", "exec_command"] {
            if let Some(shell) = direct(name) {
                // Shell definitions also reach agents with no companion tools.
                // Check the argument descriptions as well as the top-level
                // text.
                let description = shell.description.as_deref().expect("description");
                let schema = shell.parameters.as_ref().expect("schema").to_string();
                for ungranted in [
                    "cancel",
                    "`read`",
                    "`grep`",
                    "`find`",
                    "`workdir`",
                    "`dir_lock`",
                ] {
                    assert!(
                        !description.contains(ungranted) && !schema.contains(ungranted),
                        "{case}: {name} references {ungranted}"
                    );
                }
            }
        }
        for name in ["replace", "gpt_shell", "status"] {
            assert!(direct(name).is_none(), "{case}: direct {name}");
        }
        for name in ["replace", "gpt_shell", "wait", "exec"] {
            assert!(!nested(name), "{case}: nested {name}");
        }
        let wait = direct("wait").expect("native wait");
        let wait_properties = &wait.parameters.as_ref().expect("wait schema")["properties"];
        assert!(
            wait_properties["complete_only"]["description"]
                .as_str()
                .expect("complete_only guidance")
                .contains("Prefer true when only the final outcome matters.")
        );
        assert!(!text.contains("when only the final outcome matters"));
        assert_eq!(nested("status"), python && status && native, "{case}");
        for legacy in [
            "wait(tools.",
            "wait(h)",
            "select([",
            "results = wait(",
            "\nview(",
            "`view(",
        ] {
            assert!(!text.contains(legacy), "{case}: legacy guidance {legacy}");
        }
        assert_eq!(
            text.matches("`recall(id)`").count(),
            usize::from(python),
            "{case}: recall guidance"
        );
        for (needle, expected) in [
            ("`exec`", python),
            ("### Python functions inside `exec`", python),
            ("`tools.NAME(keyword=value)` starts a call", python),
            (
                "`print` formats shell results, including in lists of tool results.",
                python,
            ),
            ("Bare aliases: ", false),
            ("Prefer `exec`", python && native),
            ("Call catalog functions as Python", python && !native),
            (
                "For information about Tau load `tau-self-knowledge`.",
                (native || python) && !denied.contains(&"skill"),
            ),
            (
                "s = await tools.skill(query=",
                python && !denied.contains(&"skill"),
            ),
            ("### Shell workdirs", native && !denied.contains(&"workdir")),
            ("`tau-status:", status),
            (
                "A trailer can be your only text alongside a tool call",
                status,
            ),
            ("await tools.status(", false),
            (
                "save the `update` future",
                python && !denied.contains(&"dir_lock"),
            ),
            (
                "Start independent calls together. Prefer parallel tool calls over sequential shell commands.",
                python,
            ),
            ("pending_calls()", python),
            ("async for event in updates(f)", python),
            (
                "Updates are best-effort; await `f` for the final result.",
                python,
            ),
            ("notify(text)` can wake you before completion", python),
            (
                "load `tau-self-knowledge-codemode-streaming`",
                python && !denied.contains(&"skill"),
            ),
            ("await tools.cancel(handle=f.handle)", false),
            (
                "cancel(*, handle: int = ..., tool_call_id: str = ..., timeout: int = 0); Request cooperative cancellation by future handle (`f.handle`) or outer call ID. `timeout` sets or replaces the delay in seconds. Await the original call for its outcome.",
                python && !denied.contains(&"cancel"),
            ),
            (
                "workdir(*, path: str = ...) -> str; Get or change the working directory.",
                python,
            ),
            (
                "```python",
                python && (!denied.contains(&"shell") || !denied.contains(&"exec_command")),
            ),
            (
                "a = shell(command=\"git status --short\")\nb = shell(command=\"git diff --stat\")",
                python && !denied.contains(&"shell"),
            ),
            (
                "a = exec_command(cmd=\"git status --short\")\nb = exec_command(cmd=\"git diff --stat\")",
                python && denied.contains(&"shell") && !denied.contains(&"exec_command"),
            ),
            (
                "results = await asyncio.gather(a, b)\nprint(results)",
                python && (!denied.contains(&"shell") || !denied.contains(&"exec_command")),
            ),
            ("print_image", false),
        ] {
            assert_eq!(text.contains(needle), expected, "{case}: {needle}");
        }
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn scheme_exec_grammar_requires_both_scheme_and_route_support() {
    for (scheme, enabled) in [(true, true), (true, false), (false, true)] {
        let state = TempDir::new().expect("test state");
        let mut h =
            lock_loss::boot_locking_shell(state.path(), tau_proto::SessionStartReason::Initial);
        install_inventory(&mut h, Codemode::Hybrid);
        if scheme {
            h.config.accepted_harness_settings.startup.codemode = serde_json::from_value(
                serde_json::json!([{"mode":"hybrid","interpreter":"scheme"}]),
            )
            .expect("policy");
        }
        if enabled {
            for model in h.provider_runtime.model_info.values_mut() {
                model
                    .tags
                    .push(tau_proto::ModelTag::new(tau_proto::SCHEME_EXEC_GRAMMAR_TAG));
            }
        }
        let cid = inventory_agent(&mut h, ShellToolStyle::Replace, true);
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("inventory".into()))
            .expect("dispatch");
        let prompt = read_nth_prompt_created(&h, 0);
        let exec = prompt
            .tools
            .iter()
            .find(|tool| tool.name.as_str() == "exec")
            .expect("exec");
        let code = &exec.parameters.as_ref().expect("schema")["properties"]["code"];
        assert_eq!(
            code.get(tau_proto::SCHEME_EXEC_MARKER)
                .and_then(serde_json::Value::as_bool),
            (scheme && enabled).then_some(true)
        );
        h.shutdown().expect("shutdown");
    }
}
