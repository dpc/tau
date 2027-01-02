//! Model-owned outer calls through the real built-in workers.

use std::os::unix::fs::symlink;

use tau_config::settings::{Codemode, Interpreter, ShellToolStyle};

use super::*;

mod apply_patch;
mod cancellation;
mod delegation;
mod images;
mod information;
mod messaging;
mod monitor;
mod peer_cancellation;
mod pressure;
mod scheme;
mod scoped;
mod skill_queries;
mod status;
mod validation;

fn setup(dir: &std::path::Path, enabled: bool) -> (Harness, AgentPromptCreated) {
    let mut h = quiet_provider_harness(dir).expect("harness");
    enable_worker(&mut h, Codemode::Hybrid);
    connect_ready_configured_extension(
        &mut h,
        "nested-owner",
        "nested-owner",
        tau_proto::ClientKind::Tool,
    );
    for name in [
        "structured",
        "hidden",
        "streamed",
        "shell_fixture",
        "unsigned",
        "direct",
        "image",
        "scalar",
        "union",
    ] {
        let mut spec = shared_test_tool_spec(name);
        if name == "scalar" {
            spec.parameters = Some(serde_json::json!({"type":["string","null"]}));
        }
        if name == "union" {
            spec.parameters = Some(serde_json::json!({"type":["object","null"]}));
        }
        spec.exec_signature = matches!(name, "structured" | "direct").then(|| "() -> dict".into());
        if name == "direct" {
            spec.tags
                .push(tau_proto::ToolTag::new(tau_proto::TOOL_DIRECT_ONLY_TAG));
        }
        if name == "image" {
            spec.tags
                .push(tau_proto::ToolTag::new("provider-content:image"));
        }
        spec.enabled_by_default = name != "hidden";
        if matches!(name, "streamed" | "shell_fixture") {
            spec.tags
                .push(tau_proto::ToolTag::new(tau_proto::TOOL_OUTPUT_STREAM_TAG));
        }
        if name == "shell_fixture" {
            spec.tags
                .push(tau_proto::ToolTag::new("shell:exec:generic"));
        }
        h.tool_routing
            .registry
            .register(&crate::test_connection_id("nested-owner"), spec);
    }
    let prompt = start_exec_prompt(&mut h, enabled);
    (h, prompt)
}

fn enable_worker(h: &mut Harness, mode: Codemode) {
    h.config.accepted_harness_settings.startup.codemode = mode.into();
    h.install_internal_tool_handlers(Vec::new());
    h.runtime_io.codemode.install_workers(
        &h.config.accepted_harness_settings.startup.codemode,
        &crate::codemode::test_executable(),
    );
}

fn start_exec_prompt(h: &mut Harness, enabled: bool) -> AgentPromptCreated {
    if enabled {
        h.config
            .available_roles
            .get_mut(&h.config.selected_role)
            .expect("configured role")
            .enable_tools
            .push(ToolName::new("exec"));
    }
    let cid = ensure_test_user_agent(h);
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("run a snippet".into()))
        .expect("dispatch fixture");
    let prompt = read_nth_prompt_created(h, 0);
    assert_eq!(
        h.resolve_enabled_tool_spec_for_prompt(&ToolName::new("exec"), &prompt.agent_prompt_id)
            .is_some(),
        enabled
    );
    prompt
}

fn assert_exclusive_tools<const N: usize>(prompt: &AgentPromptCreated, expected: [&str; N]) {
    assert_eq!(
        prompt
            .tools
            .iter()
            .map(|spec| spec.name.as_str())
            .collect::<std::collections::BTreeSet<_>>(),
        std::collections::BTreeSet::from(expected)
    );
}

#[test]
fn nested_empty_terminal_completes_with_none() {
    let td = TempDir::new().expect("test directory");
    let (mut h, prompt) = setup(td.path(), true);
    batch(
        &mut h,
        &prompt,
        &[(
            "outer",
            "main",
            "assert await tools.structured() is None\nprint('continued', end='')",
        )],
    );
    callback(&mut h);
    let [id] = <[_; 1]>::try_from(nested_calls(&h, "outer", "structured")).expect("nested call");
    // A best-effort tool such as papercut completes without a model payload,
    // even when its UI display signals a failure.
    let mut result = final_tool_result(id.as_str(), "structured", "");
    result.result = CborValue::Null;
    result.display = Some(tau_proto::ToolUseState {
        status: tau_proto::ToolUseStatus::Warning,
        status_text: "not recorded".into(),
        ..Default::default()
    });
    h.handle_extension_event_inner(
        &crate::test_connection_id("nested-owner"),
        Event::ToolResultReported(result),
    )
    .expect("empty terminal");
    assert_snippet_result(&mut h, "continued");
    h.shutdown().expect("shutdown");
}

#[test]
fn nested_papercut_listing_keeps_snapshot_headers_without_doubling_large_results() {
    let td = TempDir::new().expect("test directory");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    enable_worker(&mut h, Codemode::ExecOnly);
    connect_ready_configured_extension(&mut h, "fixture", "fixture", tau_proto::ClientKind::Tool);
    let owner = crate::test_connection_id("fixture");
    h.extensions
        .entries
        .get_mut(&owner)
        .expect("fixture")
        .tool_prefix = Some(tau_proto::ToolNamePrefix::parse("a").expect("prefix"));
    for (name, group) in [
        ("a_papercut_list", "a_papercut_history"),
        ("a_my_papercut_list", "a_my_papercut_history"),
    ] {
        let mut tool = shared_test_tool_spec(name);
        tool.exec_signature = Some("() -> str".into());
        h.tool_routing.registry.register_with_prompt_fragment(
            &owner,
            tau_core::ToolRegistration {
                tool,
                tool_group: Some(tau_proto::ToolGroup {
                    name: tau_proto::ToolGroupName::new(group),
                    prompt_fragment: None,
                }),
                prompt_fragment: None,
            },
        );
    }
    let prompt = start_exec_prompt(&mut h, true);
    let code = r#"
empty = tools.a_papercut_list()
large = tools.a_papercut_list()
other = tools.a_my_papercut_list()
assert await empty == 'generation: ' + '0' * 64 + '\ncount: 0'
listing = await large
assert listing.startswith('generation: ' + '1' * 64 + '\ncount: 1\n\n1: ')
assert len(listing) > 40960 and listing.endswith('[session]\n')
assert await other == 'plain'
print('listed', end='')
"#;
    batch(&mut h, &prompt, &[("outer", "main", code)]);
    for _ in 0..4 {
        callback(&mut h);
    }
    let [empty, large] =
        <[_; 2]>::try_from(nested_calls(&h, "outer", "a_papercut_list")).expect("lists");
    let [other] =
        <[_; 1]>::try_from(nested_calls(&h, "outer", "a_my_papercut_list")).expect("other");
    for (id, name, count, body) in [
        (empty, "a_papercut_list", "0", String::new()),
        (
            large,
            "a_papercut_list",
            "1",
            format!("1: {} [session]\n", "a".repeat(40960)),
        ),
        (other, "a_my_papercut_list", "1", "plain".to_owned()),
    ] {
        let mut result = final_tool_result(id.as_str(), name, "");
        result.result = tau_proto::ToolOutput::new()
            .custom_header("generation", count.repeat(64))
            .custom_header("count", count)
            .body(body)
            .into_cbor()
            .expect("list");
        h.handle_extension_event_inner(&owner, Event::ToolResultReported(result))
            .expect("listed");
    }
    assert_snippet_result(&mut h, "listed");
    h.shutdown().expect("shutdown");
}

#[test]
fn nested_web_results_keep_adapter_attribution_in_python_and_scheme() {
    let search_name = "websearch_hybrid_search";
    let fetch_name = "websearch_hybrid_fetch";
    for interpreter in [Interpreter::Python, Interpreter::Scheme] {
        let td = TempDir::new().expect("directory");
        let mut h = quiet_provider_harness(td.path()).expect("harness");
        enable_worker(&mut h, Codemode::ExecOnly);
        if interpreter == Interpreter::Scheme {
            scheme::add_scheme(&mut h, false, false);
            let cid = ensure_test_user_agent(&mut h);
            scheme::select(&mut h, &cid, "test/scheme");
        }
        connect_ready_configured_extension(&mut h, "web", "web", tau_proto::ClientKind::Tool);
        let owner = crate::test_connection_id("web");
        for (name, alias, tag, arg) in [
            (
                search_name,
                "web_search",
                tau_proto::WEB_SEARCH_TOOL_TAG,
                "query",
            ),
            (
                fetch_name,
                "web_fetch",
                tau_proto::WEB_FETCH_TOOL_TAG,
                "url",
            ),
        ] {
            let mut tool = shared_test_tool_spec(name);
            tool.model_visible_name = Some(ToolName::new(alias));
            tool.tags.push(tau_proto::ToolTag::new(tag));
            tool.tags
                .push(tau_proto::ToolTag::new(tau_proto::TURN_DATA_FETCH_TOOL_TAG));
            h.config
                .available_roles
                .get_mut(&h.config.selected_role)
                .expect("role")
                .enable_tools
                .push(ToolName::new(alias));
            tool.parameters = Some(serde_json::json!({
                "type": "object",
                "properties": {
                    (arg): {"type": "string"},
                    "provider": {"type": "string", "enum": ["exa", "parallel"]},
                },
                "required": [arg],
                "additionalProperties": false,
            }));
            tool.exec_signature = Some(format!(
                "(*, {arg}: str, provider: str = ...) -> str; providers: exa, parallel."
            ));
            h.tool_routing.registry.register(&owner, tool);
        }
        let prompt = start_exec_prompt(&mut h, true);
        assert_exclusive_tools(&prompt, ["exec", "wait"]);
        let outer = ToolCallId::from("catalog");
        h.prompt_coordination
            .prompt_runtime
            .record_tool_call_prompt(outer.clone(), prompt.agent_prompt_id.clone());
        let family = h.discover(&prompt.agent_id, &outer, "web");
        for alias in ["web_search", "web_fetch"] {
            assert!(
                family
                    .lines()
                    .any(|line| line.starts_with(alias)
                        && line.contains("providers: exa, parallel.")),
                "{alias} absent in {interpreter:?} catalog"
            );
        }
        let code = match interpreter {
            Interpreter::Python => {
                r#"
search = tools.web_search(query="retention policy")
fetch = tools.web_fetch(url="https://example.com/article?a=b", provider="exa")
assert await search == 'adapter: parallel\noperation: search\n\nsearch body'
assert await fetch == 'adapter: exa\noperation: fetch\n\npage body'
print('web-attributed', end='')
"#
            }
            Interpreter::Scheme => {
                r#"
(define search ((import-tool "functions" "web_search") 'query "retention policy"))
(define fetch ((import-tool "functions" "web_fetch") 'url "https://example.com/article?a=b" 'provider "exa"))
(string-append (wait search) "\n" (wait fetch))
"#
            }
        };
        batch(&mut h, &prompt, &[("outer", "main", code)]);
        // Scheme resolves each imported procedure through a separate callback.
        let callbacks = if interpreter == Interpreter::Scheme {
            4
        } else {
            3
        };
        for _ in 0..callbacks {
            callback(&mut h);
        }
        for (tool, adapter, operation, body) in [
            (search_name, "parallel", "search", "search body"),
            (fetch_name, "exa", "fetch", "page body"),
        ] {
            let [id]: [_; 1] = nested_calls(&h, "outer", tool)
                .try_into()
                .unwrap_or_else(|calls| {
                    let events = event_log_events(&h)
                        .into_iter()
                        .filter(|event| {
                            matches!(
                                event,
                                Event::ToolStarted(_)
                                    | Event::ProviderToolError(_)
                                    | Event::ToolRequest(_)
                            )
                        })
                        .collect::<Vec<_>>();
                    panic!("{interpreter:?} {tool} calls: {calls:?}; events: {events:?}");
                });
            let mut result = final_tool_result(id.as_str(), tool, "");
            result.result = tau_proto::ToolOutput::new()
                .custom_header("adapter", adapter)
                .custom_header("operation", operation)
                .body(body)
                .into_cbor()
                .expect("web result");
            h.handle_extension_event_inner(&owner, Event::ToolResultReported(result))
                .expect("complete tool");
        }
        let expected = match interpreter {
            Interpreter::Python => "web-attributed",
            Interpreter::Scheme => {
                "adapter: parallel\noperation: search\n\nsearch body\nadapter: exa\noperation: fetch\n\npage body"
            }
        };
        assert_snippet_result(&mut h, expected);
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn nested_workdir_returns_the_shell_instances_path() {
    let state = TempDir::new().expect("test state");
    let mut h = real_shell_harness(state.path(), Codemode::ExecOnly);
    let cwd = h.session_runtime.project_root.display().to_string();
    let next = h.session_runtime.project_root.join("next");
    std::fs::create_dir(&next).expect("workdir");
    symlink("next", h.session_runtime.project_root.join("alias")).expect("link");
    // A committed setter requires the real discovery source and its ACK.
    // The ordinary synthetic prompt helper skips that initial handshake.
    let cid = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    lock_loss::pump_until(&mut h, |h| h.agent_context_ready_for(&cid));
    let prompt = start_exec_prompt(&mut h, true);
    assert_exclusive_tools(&prompt, ["exec", "wait"]);
    assert!(!prompt.system_prompt.contains("Prefer `exec`"));
    assert!(prompt.system_prompt.contains("workdir("));
    assert_snippet(
        &mut h,
        &prompt,
        &format!(
            "assert await tools.workdir() == {cwd:?}\npath = await tools.workdir(path='alias')\nassert path == await tools.workdir(), path\nprint(path, end='')"
        ),
        next.to_str().expect("path"),
    );
    h.shutdown().expect("shutdown");
}

#[test]
fn nested_lock_survives_snippet_cancellation_and_can_be_released() {
    let state = TempDir::new().expect("test state");
    let mut h = lock_loss::boot_locking_shell(state.path(), tau_proto::SessionStartReason::Initial);
    enable_worker(&mut h, Codemode::ExecOnly);
    let holder = start_exec_prompt(&mut h, true);
    assert_exclusive_tools(&holder, ["exec", "wait"]);
    batch(
        &mut h,
        &holder,
        &[(
            "hold",
            "main",
            r#"lock = tools.dir_lock
r = await lock(command="update", directory=".")
assert r == {}, r
print("held", end='')"#,
        )],
    );
    assert_eq!(snippet_result_for(&mut h, "hold").as_text(), Some("held"));
    let holder_next = read_nth_prompt_created(&h, 1);

    let waiter_id = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    finish_test_agent_context_wait(&mut h, &waiter_id);
    h.dispatch_prompt_for_agent(&waiter_id, PendingPrompt::user("wait for the lock".into()))
        .expect("start second agent");
    let waiter = read_nth_prompt_created(&h, 2);
    batch(
        &mut h,
        &waiter,
        &[(
            "interrupted",
            "main",
            r#"pending = tools.dir_lock(command="update", directory=".")
event = await next_update(pending.handle)
blocker = event["update"]["message"]
await pending"#,
        )],
    );
    // Start the call, read the real extension's progress, then park awaiting
    // the grant.
    for _ in 0..3 {
        callback(&mut h);
    }
    let [child]: [ToolCallId; 1] = nested_calls(&h, "interrupted", "dir_lock")
        .try_into()
        .expect("one pending lock");
    h.publish_tool_cancel_request_for(&waiter_id, None, "interrupted".into())
        .expect("cancel snippet waiting for the lock");
    h.process_tool_cancellation_deadlines(Instant::now());
    lock_loss::pump_until(&mut h, |h| {
        event_log_contains_any_source(
            h,
            |event| matches!(event, Event::ToolCancelled(r) if r.call_id.as_str() == "interrupted"),
        )
    });
    assert!(!event_log_contains_any_source(
        &h,
        |event| matches!(event, Event::ToolCancelled(r) if r.call_id == child)
    ));
    let waiter_recovery = read_nth_prompt_created(&h, 3);

    batch(
        &mut h,
        &holder_next,
        &[(
            "release",
            "main",
            r#"assert await lock(command="unlock", directory=".") == {}
print("released", end='')"#,
        )],
    );
    assert_eq!(
        snippet_result_for(&mut h, "release").as_text(),
        Some("released")
    );
    batch(
        &mut h,
        &waiter_recovery,
        &[(
            "recover",
            "main",
            r#"assert "waiting for directory lock" in blocker
recoverable = pending_calls()
assert len(recoverable) == 1 and recoverable[0] is pending
assert await recoverable[0] == {}
assert pending_calls() == []
assert await tools.dir_lock(command="unlock", directory=".") == {}
print(blocker, end='')"#,
        )],
    );
    let recovered = snippet_result_for(&mut h, "recover");
    assert!(
        recovered
            .as_text()
            .expect("blocker snapshot")
            .contains(holder.agent_id.as_str())
    );
    h.shutdown().expect("shutdown");
}

#[test]
fn nested_lock_requires_a_role_grant_even_when_shell_locking_is_enabled() {
    let state = TempDir::new().expect("test state");
    let mut h = lock_loss::boot_locking_shell(state.path(), tau_proto::SessionStartReason::Initial);
    enable_worker(&mut h, Codemode::ExecOnly);
    let role = h
        .config
        .available_roles
        .get_mut(&h.config.selected_role)
        .expect("configured role");
    role.enable_tools.retain(|tool| tool.as_str() != "dir_lock");
    role.disable_tools.push(ToolName::new("dir_lock"));
    let prompt = start_exec_prompt(&mut h, true);
    assert!(
        !prompt
            .system_prompt
            .lines()
            .any(|line| line.starts_with("dir_lock("))
    );
    assert_snippet(
        &mut h,
        &prompt,
        r#"try:
    import_tool("functions", "dir_lock")
    assert False
except RuntimeError:
    denied = "not granted"
print(denied, end='')"#,
        "not granted",
    );
    h.shutdown().expect("shutdown");
}

fn real_shell_harness(state: &std::path::Path, mode: Codemode) -> Harness {
    let mut h = quiet_provider_with_tools(
        "s1",
        state,
        tau_proto::SessionStartReason::Initial,
        crate::HarnessStorageMode::Durable,
        None,
        vec![crate::harness::InProcessTool {
            name: "shell",
            tool_prefix: None,
            runner: |r, w, root| {
                tau_ext_shell::run_for_test_harness(r, w, root).map_err(|e| e.to_string())
            },
        }],
    )
    .expect("boot real shell and quiet provider");
    enable_worker(&mut h, mode);
    h.config
        .available_roles
        .get_mut(&h.config.selected_role)
        .expect("configured role")
        .enable_tools
        .extend(["workdir", "bash", "exec_command"].map(ToolName::new));
    h
}

/// Real registrations keep workdir, locks, and blob transfers alongside Bash
/// in both direct definitions and the nested catalog.
#[test]
fn generic_bash_keeps_auxiliary_tools_across_modes() {
    for mode in [Codemode::Disabled, Codemode::Hybrid, Codemode::ExecOnly] {
        let state = TempDir::new().expect("test state");
        let mut h =
            lock_loss::boot_locking_shell(state.path(), tau_proto::SessionStartReason::Initial);
        enable_worker(&mut h, mode);
        let role = h
            .config
            .available_roles
            .get_mut(&h.config.selected_role)
            .expect("role");
        role.enable_tools.clear();
        role.tools = None;
        let prompt = start_exec_prompt(&mut h, mode != Codemode::Disabled);
        for name in [
            "bash",
            "shell",
            "exec_command",
            "read",
            "edit",
            "write",
            "grep",
            "find",
            "ls",
            "workdir",
            "dir_lock",
            "blob_export",
            "blob_import",
        ] {
            let direct = prompt
                .tools
                .iter()
                .any(|t| t.model_visible_name.as_ref().unwrap_or(&t.name).as_str() == name);
            let nested = prompt
                .system_prompt
                .lines()
                .any(|line| line.starts_with(&format!("{name}(")));
            let default_enabled = matches!(
                name,
                "bash" | "workdir" | "dir_lock" | "blob_export" | "blob_import"
            );
            assert_eq!(
                direct,
                default_enabled && mode != Codemode::ExecOnly,
                "{mode:?}: direct {name}"
            );
            assert_eq!(
                nested,
                default_enabled && mode != Codemode::Disabled,
                "{mode:?}: nested {name}"
            );
        }
        if mode != Codemode::Disabled {
            assert_snippet(
                &mut h,
                &prompt,
                r#"print((await bash(command='v=(yes); printf %s "${v[0]}"'))['stdout'], end='')"#,
                "yes",
            );
        }
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn inline_result_survives_exception_without_repeating_the_call() {
    let state = TempDir::new().expect("test state");
    let mut h = real_shell_harness(state.path(), Codemode::Hybrid);
    let prompt = start_exec_prompt(&mut h, true);
    batch(
        &mut h,
        &prompt,
        &[(
            "failed",
            "main",
            r#"(await exec_command(cmd="echo once; exit 7"))["typo"]"#,
        )],
    );
    lock_loss::pump_until(&mut h, |h| {
        event_log_contains_any_source(h, |e| {
            let Event::ProviderToolError(error) = e else {
                return false;
            };
            if error.call_id.as_str() != "failed" {
                return false;
            }
            let mut rendered = String::new();
            tau_proto::write_provider_tool_result_text(
                error.details.as_ref().expect("diagnostic"),
                tau_proto::ProviderToolResultStatus::Error {
                    message: &error.message,
                },
                &mut rendered,
            )
            .expect("render response");
            assert!(error.message.contains("typo"));
            assert!(rendered.contains("typo"));
            assert!(rendered.ends_with("\n\ncall-trace:\n1 exec_command exit 7"));
            true
        })
    });
    let continuation = read_nth_prompt_created(&h, 1);
    batch(
        &mut h,
        &continuation,
        &[(
            "recover",
            "main",
            r#"
assert pending_calls() == []
lookup = recall
snapshot = lookup(1)
snapshot['stdout'] = 'changed'
assert recall(1).shell_process_facts.exit_code == 7
print(recall(1).stdout.strip(), end='')
"#,
        )],
    );
    assert_eq!(snippet_with_log(&mut h, "recover").as_text(), Some("once"));
    h.shutdown().expect("shutdown");
}

#[test]
fn formatted_shell_output_uses_handles_not_list_positions() {
    let state = TempDir::new().expect("test state");
    let mut h = real_shell_harness(state.path(), Codemode::Hybrid);
    let prompt = start_exec_prompt(&mut h, true);
    let code = r#"a = exec_command(cmd="echo 'ready [cr]'")
b = exec_command(cmd="printf west >&2; exit 3")
results = await asyncio.gather(b, a)
print(results)
assert results[0].stderr == 'west' and results[1].stdout == 'ready [cr]\n'
print(recall(a.handle))"#;
    batch(&mut h, &prompt, &[("outer", "main", code)]);
    let output = snippet_with_log(&mut h, "outer");
    let east = "1 exec_command: echo 'ready [cr]'\nexit: 0\n\nready [cr]";
    assert_eq!(
        output.as_text().expect("formatted output"),
        format!(
            "2 exec_command: printf west >&2; exit 3\nexit: 3\n\nwest [no_nl]\n\n{east}\n{east}\n\ncall-trace:\n1 exec_command ok\n2 exec_command exit 3 stderr"
        )
    );
    h.shutdown().expect("shutdown");
}

#[test]
fn nested_shell_aliases_return_buffered_output_and_process_status() {
    let state = TempDir::new().expect("test state");
    let mut h = real_shell_harness(state.path(), Codemode::Hybrid);
    let prompt = start_exec_prompt(&mut h, true);
    let code = r#"
import asyncio
first_handle = exec_command(cmd='echo hello; exit 7')
second_handle = bash(command='echo world >&2', stream=False)
first, second = await asyncio.gather(first_handle, second_handle)
assert isinstance(first, dict)
assert first.stdout == first.get('stdout') == 'hello\n'
assert first.shell_process_facts.exit_code == 7
assert first['shell_process_facts']['exit_code'] == 7
assert first['stdout'] == 'hello\n' and not first['stderr']
assert second['stderr'] == 'world\n' and not second['stdout']
assert second['shell_process_facts']['exit_code'] == 0
streaming_enabled = await tools.bash(command='echo captured', stream=True)
assert streaming_enabled['body'].strip() == 'captured', streaming_enabled
assert (await tools.exec_command(cmd='echo direct')).stdout == 'direct\n'
try:
    exec_command(command='echo old')
except RuntimeError as exc:
    assert 'missing required argument(s): `cmd`' in str(exc), exc
else:
    assert False, 'the old command keyword must be rejected'
print(first['body'].strip() + '; ' + second['body'].strip(), end='')
"#;
    assert_snippet(&mut h, &prompt, code, "hello; world");
    assert!(event_log_contains_any_source(&h, |e| matches!(e,
        Event::ToolStarted(s) if s.parent_call_id.is_some() && s.tool_name.as_str() == "gpt_shell" &&
        s.model_visible_name.as_ref().is_some_and(|name| name.as_str() == "exec_command")
    )));
    h.shutdown().expect("shutdown");
}

#[test]
fn bare_shell_binding_and_call_follow_the_role_grant() {
    for (granted, denied) in [("bash", "exec_command"), ("exec_command", "bash")] {
        let state = TempDir::new().expect("test state");
        let mut h = real_shell_harness(state.path(), Codemode::ExecOnly);
        let role = h
            .config
            .available_roles
            .get_mut(&h.config.selected_role)
            .expect("configured role");
        role.enable_tools.retain(|tool| tool.as_str() != denied);
        role.disable_tools
            .extend([denied, "read", "edit"].map(ToolName::new));
        let prompt = start_exec_prompt(&mut h, true);
        let arg = |name| {
            if name == "exec_command" {
                "cmd"
            } else {
                "command"
            }
        };
        let granted_arg = arg(granted);
        let denied_arg = arg(denied);
        assert!(
            prompt
                .system_prompt
                .contains(&format!("a = {granted}({granted_arg}="))
        );
        assert!(
            !prompt
                .system_prompt
                .contains(&format!("a = {denied}({denied_arg}="))
        );
        let code = format!(
            r#"
try:
    denied = {denied}
    assert False, 'binding should be denied'
except RuntimeError as exc:
    assert 'tool not enabled' in str(exc), exc
try:
    {denied}({denied_arg}='echo denied', stream=False)
    assert False, 'call should be denied'
except RuntimeError as exc:
    assert 'tool not enabled' in str(exc), exc
print((await {granted}({granted_arg}='echo granted', stream=False))['stdout'].strip(), end='')
"#
        );
        assert_snippet(&mut h, &prompt, &code, "granted");
        assert!(!event_log_contains_any_source(&h, |e| matches!(e,
            Event::ToolStarted(s) if s.parent_call_id.is_some()
                && s.model_visible_name.as_ref().unwrap_or(&s.tool_name).as_str() == denied
        )));
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn shell_alias_and_signature_are_in_the_injected_catalog() {
    let state = TempDir::new().expect("test state");
    let mut h = real_shell_harness(state.path(), Codemode::Hybrid);
    let prompt = start_exec_prompt(&mut h, true);
    assert!(prompt.system_prompt.contains("Prefer `exec`"));
    assert!(prompt.tools.iter().any(|tool| tool.name.as_str() == "exec"));
    assert!(prompt.tools.iter().any(|tool| {
        tool.model_visible_name
            .as_ref()
            .unwrap_or(&tool.name)
            .as_str()
            == "exec_command"
    }));
    let (instructions, catalog) = prompt
        .system_prompt
        .split_once("### Python functions inside `exec`")
        .expect("exec fragment");
    assert!(!instructions.contains("signature("));
    let line = catalog
        .lines()
        .find(|line| line.starts_with("exec_command("))
        .expect("shell catalog entry");
    assert!(line.contains("shell_process_facts:") && line.contains("; update:"));
    assert!(line.contains("retained_rendered_bytes:"));
    assert!(line.contains("Nonzero exit isn't a `ToolError`"));
    for field in [
        "cmd: str",
        "workdir: str",
        "stdout: str",
        "stderr: str",
        "valid_utf8: bool",
        "truncated: bool",
    ] {
        assert!(line.contains(field), "{line}");
    }
    assert!(!catalog.lines().any(|l| l.starts_with("gpt_shell(")));
    h.shutdown().expect("shutdown");
}

#[test]
fn shell_example_in_the_rendered_fragment_runs_as_written() {
    use std::process::Command;

    for (mode, shell_alias, command_arg) in [
        (Codemode::Hybrid, "bash", "command"),
        (Codemode::ExecOnly, "exec_command", "cmd"),
    ] {
        let state = TempDir::new().expect("test state");
        let mut h = real_shell_harness(state.path(), mode);
        let repo = Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(&h.session_runtime.project_root)
            .output()
            .expect("run git init");
        assert!(repo.status.success(), "{repo:?}");
        if mode == Codemode::ExecOnly {
            let role = h
                .config
                .available_roles
                .get_mut(&h.config.selected_role)
                .expect("configured role");
            role.enable_tools.retain(|name| name.as_str() != "bash");
            role.disable_tools.push(ToolName::new("bash"));
        }
        let prompt = start_exec_prompt(&mut h, true);
        let (instructions, catalog) = prompt
            .system_prompt
            .split_once("### Python functions inside `exec`")
            .expect("exec catalog");
        assert!(
            catalog
                .lines()
                .any(|line| line.starts_with(&format!("{shell_alias}(")))
        );
        let examples: Vec<_> = instructions
            .split("```python\n")
            .skip(1)
            .map(|section| section.split_once("\n```").expect("closed example").0)
            .collect();
        let [group] = examples.as_slice() else {
            panic!("expected one shell example");
        };
        assert!(
            group.starts_with(&format!("a = {shell_alias}({command_arg}=")),
            "{group}"
        );
        batch(&mut h, &prompt, &[("outer", "main", group)]);
        let output = snippet_result(&mut h);
        assert_eq!(
            output.as_text().expect("printed outcome").trim_end(),
            format!(
                "1 {shell_alias}: git status --short\nexit: 0\n\n2 {shell_alias}: git diff --stat\nexit: 0"
            )
        );
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn rendered_guidance_matches_direct_grants_and_omits_example_without_shell() {
    for (mode, parallel) in [
        (Codemode::Disabled, true),
        (Codemode::Disabled, false),
        (Codemode::Hybrid, true),
        (Codemode::ExecOnly, true),
        (Codemode::ExecOnly, false),
    ] {
        let state = TempDir::new().expect("test state");
        let mut h = quiet_provider_harness(state.path()).expect("harness");
        if mode != Codemode::Disabled {
            enable_worker(&mut h, mode);
        }
        for model in h.provider_runtime.model_info.values_mut() {
            model.supported_tool_types.push(tau_proto::ToolType::Custom);
            model.supports_parallel_tool_calls = parallel;
        }
        connect_ready_configured_extension(
            &mut h,
            "direct-controls",
            "direct-controls",
            tau_proto::ClientKind::Tool,
        );
        h.tool_routing.registry.register(
            &crate::test_connection_id("direct-controls"),
            shared_test_tool_spec("cancel"),
        );
        let skill = tau_harness_tools::builtin_handlers()
            .iter()
            .flat_map(|handler| handler.tool_specs())
            .find(|spec| spec.name.as_str() == "skill")
            .expect("built-in skill");
        h.tool_routing.registry.register_internal_with_metadata(
            crate::harness::harness_connection_id(),
            tau_core::ToolRegistration {
                tool_group: None,
                prompt_fragment: None,
                tool: skill,
            },
        );
        // This tag changes direct output classification, not the nested shell
        // result shape.
        let mut background = shared_test_tool_spec("background");
        background.exec_signature = Some("() -> dict".into());
        background.tags.push(tau_proto::ToolTag::new("shell:exec"));
        h.tool_routing
            .registry
            .register(&crate::test_connection_id("direct-controls"), background);
        h.config
            .available_roles
            .get_mut(&h.config.selected_role)
            .expect("configured role")
            .enable_tools
            .extend(["wait", "cancel", "skill", "background"].map(ToolName::new));
        let prompt = start_exec_prompt(&mut h, mode != Codemode::Disabled);
        let exec = prompt
            .tools
            .iter()
            .find(|spec| spec.name.as_str() == "exec");
        if mode == Codemode::Disabled {
            assert!(exec.is_none());
        } else {
            let exec = exec.expect("granted exec");
            assert_eq!(exec.tool_type, tau_proto::ToolType::Custom);
            assert!(exec.parameters.is_none());
            assert!(matches!(
                exec.format.as_ref(),
                Some(tau_proto::ToolFormat::Grammar {
                    syntax: tau_proto::ToolGrammarSyntax::Lark,
                    definition,
                }) if definition.contains("PRAGMA_LINE: /# tau:")
            ));
        }
        let instructions = &prompt.system_prompt;
        assert_eq!(
            instructions
                .lines()
                .filter(|line| *line == "Be concise.")
                .count(),
            1,
            "{mode:?}: brevity instruction"
        );
        assert_eq!(
            instructions.contains("notify(text)"),
            mode != Codemode::Disabled
        );
        let direct = mode != Codemode::ExecOnly;
        let hybrid = mode == Codemode::Hybrid;
        for (tool, available) in [("wait", true), ("cancel", direct), ("skill", direct)] {
            assert_eq!(
                prompt.tools.iter().any(|spec| spec.name.as_str() == tool),
                available,
                "{mode:?}: {tool} grant"
            );
        }
        assert!(instructions.contains("For information about Tau load `tau-self-knowledge`."));
        assert_eq!(
            instructions.contains("s = await tools.skill(query="),
            !matches!(mode, Codemode::Disabled)
        );
        assert!(!instructions.contains("For child replies"));
        assert_eq!(
            instructions.contains("### Python functions inside `exec`"),
            mode != Codemode::Disabled
        );
        assert_eq!(instructions.matches("Use native `wait`").count(), 1);
        assert_eq!(
            instructions.contains("tool syntax in a final answer is plain text"),
            !direct
        );
        assert_eq!(
            instructions.contains("ready independent calls in the same response"),
            direct && parallel
        );
        assert_eq!(instructions.contains("at most one tool call"), !parallel);

        assert_eq!(
            instructions.contains("For tools used directly outside `exec`"),
            hybrid
        );
        assert_eq!(
            instructions.contains("background() -> dict"),
            mode != Codemode::Disabled
        );
        assert_eq!(instructions.contains("Prefer `exec`"), hybrid);
        assert!(!instructions.contains("`view("));
        assert!(!instructions.contains("Nonzero exit isn't a `ToolError`"));
        assert!(!instructions.contains("```python"));
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn nested_pi_files_use_real_worker_and_public_names() {
    let state = TempDir::new().expect("test state");
    let mut h = real_shell_harness(state.path(), Codemode::Hybrid);
    h.config.tool_policy.default_shell_tool_style = Some(ShellToolStyle::Replace);
    h.config
        .available_roles
        .get_mut(&h.config.selected_role)
        .expect("role")
        .enable_tools
        .extend(["read", "write", "edit"].map(ToolName::new));
    let prompt = start_exec_prompt(&mut h, true);
    let code = r#"
p = "dir/sample"
w = await write(path=p, content="one\nAB\nthree")
assert w == {"changed": True, "created": True, "total_bytes": 12}
assert await read(path=p, offset=2, limit=1) == "next_offset: 3\n\nAB\n"
e = await edit(path=p, edits='{"oldText":"one","newText":"1"}',oldText="AB",newText="two")
assert e == {"changed": True, "edits": 2, "total_bytes": 11}
await tools.edit(path=p, edits={"oldText":"three","newText":"3"})
await tools.edit(path=p, edits='[{"oldText":"1","newText":"I"}]')
await tools.edit(path=p, oldText="3", newText="III")
for bad in ["{", [], {"oldText":"I"}, {"oldText":"I","newText":"bad","extra":True}]:
    try:
        await edit(path=p, edits=bad)
    except Exception as exc:
        assert "invalid tool arguments" in str(exc), str(exc)
    else:
        assert False
assert await tools.read(path=p) == "I\ntwo\nIII [no_nl]"
print("verified",end="")
"#;
    batch(&mut h, &prompt, &[("outer", "main", code)]);
    let result = snippet_with_log(&mut h, "outer");
    assert!(
        result
            .as_text()
            .expect("worker output")
            .starts_with("verified\n\ncall-trace:"),
        "{result:?}"
    );
    assert_eq!(
        std::fs::read(h.session_runtime.project_root.join("dir/sample")).expect("worker output"),
        b"I\ntwo\nIII"
    );
    h.shutdown().expect("shutdown");
}

#[test]
fn nested_numbered_read_passes_a_full_mib_to_python_before_display() {
    let state = TempDir::new().expect("test state");
    let mut h = real_shell_harness(state.path(), Codemode::Hybrid);
    h.config
        .available_roles
        .get_mut(&h.config.selected_role)
        .expect("role")
        .enable_tools
        .push(ToolName::new("read"));
    h.config.tool_policy.default_shell_tool_style = Some(ShellToolStyle::Edit);
    let path = h.session_runtime.project_root.join("input");
    // Count the rendered "1 " prefix but not the final source newline.
    std::fs::write(path, format!("{}end\n", "x".repeat(1048576 - 5))).expect("write fixture");
    let prompt = start_exec_prompt(&mut h, true);
    let code = r#"
text = await tools.read(path="input")
assert len(text) == 1048576
assert text.startswith("1 x") and text.endswith("end")
print(text[-1000:])
print(text[:16000], end='')
"#;
    batch(&mut h, &prompt, &[("outer", "main", code)]);
    let result = snippet_with_log(&mut h, "outer");
    let display = result
        .as_text()
        .expect("exec display")
        .strip_suffix("\n\ncall-trace:\n1 read ok")
        .expect("footer survives truncation");
    assert!(display.len() <= 16 * 1024);
    assert!(display.contains("_tau_last_print") && display.contains("end"));
    h.shutdown().expect("shutdown");
}

#[test]
fn only_split_capture_overflow_saves_the_ordered_shell_rendering() {
    let state = TempDir::new().expect("test state");
    let mut h = real_shell_harness(state.path(), Codemode::Hybrid);
    let prompt = start_exec_prompt(&mut h, true);
    let code = r#"
cmd = 'seq -f "%063g" 16384'
exact = await tools.exec_command(cmd=cmd, stream=False)
assert len(exact['stdout']) == 1048576 and not exact['stderr']
assert exact['valid_utf8'] and not exact['truncated']
assert len(exact['body']) < len(exact['stdout'])
assert exact['output_retention']['omission'] is not None
assert exact['output_retention']['saved'] is None
r = await tools.bash(command=cmd + '; echo', stream=False)
assert r['stdout'] == exact['stdout'] and not r['stderr']
assert r['valid_utf8'] and r['truncated']
file = r['output_retention']['saved']['available']
assert file['complete_rendering'] and file['retained_rendered_bytes'] == len(r['stdout']), file
print(file['path'], end='')
"#;
    batch(&mut h, &prompt, &[("outer", "main", code)]);
    let path = snippet_result(&mut h);
    let saved = std::fs::read_to_string(path.as_text().expect("file path")).expect("saved output");
    let expected = (1..=16384)
        .map(|i| format!("{i:063}"))
        .chain(std::iter::once(String::new()))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(saved, expected);
    h.shutdown().expect("shutdown");
}

#[test]
fn discovery_uses_only_granted_aliases_and_respects_extension_opt_in() {
    for collision in [false, true] {
        let td = TempDir::new().expect("state");
        let mut h = quiet_provider_harness(td.path()).expect("harness");
        enable_worker(&mut h, Codemode::ExecOnly);
        connect_ready_configured_extension(
            &mut h,
            "inventory",
            "inventory",
            tau_proto::ClientKind::Tool,
        );
        for name in [
            "fleet",
            "fleet_snapshot",
            "fleet_snapshot_list",
            "quick_read",
            "denied_read",
            "tool",
        ] {
            if name == "tool" && !collision {
                continue;
            }
            let mut spec = shared_test_tool_spec(&format!("private_{name}"));
            spec.model_visible_name = Some(ToolName::new(name));
            spec.exec_signature = Some("() -> str".into());
            spec.description = Some("Fetch asset metadata".into());
            spec.enabled_by_default = name != "denied_read";
            if name.ends_with("read") {
                spec.tags.push(tau_proto::ToolTag::new("tool:core"));
            }
            h.tool_routing
                .registry
                .register(&crate::test_connection_id("inventory"), spec);
        }
        let prompt = start_exec_prompt(&mut h, true);
        let text = &prompt.system_prompt;
        assert!(text.contains("quick_read() -> str"));
        assert!(!text.contains("denied_read"));
        assert_eq!(text.contains("fleet_snapshot() -> str"), collision);
        if collision {
            assert!(text.contains("tool() -> str"));
            assert!(!text.contains("More families:"));
            assert_snippet(
                &mut h,
                &prompt,
                "pending = tools.tool()\nprint('launched', end='')",
                "launched",
            );
            assert_eq!(nested_calls(&h, "outer", "private_tool").len(), 1);
        } else {
            assert_snippet(
                &mut h,
                &prompt,
                r#"
family = await tools.tool(query="fleet")
assert family.startswith("fleet_snapshot() -> str\nfleet_snapshot_list() -> str\nUse =fleet"), family
assert (await tools.tool(query="=fleet")) == "fleet() -> str\nFetch asset metadata"
assert "Fetch asset metadata" in (await tools.tool(query="snapshot LIST"))
assert "exact name" in (await tools.tool(query="asset snapshot snapshot"))
assert "denied_read" not in (await tools.tool(query="denied_read"))
assert "private" not in (await tools.tool(query="private"))
assert "fleet" in (await tools.tool(query="=denied_read"))
print("ok", end='')
"#,
                "ok",
            );
        }
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn catalog_and_binding_exclude_ineligible_tools() {
    let state = TempDir::new().expect("test state");
    let (mut h, prompt) = setup(state.path(), true);
    assert_eq!(
        prompt
            .system_prompt
            .matches("### Python functions inside `exec`")
            .count(),
        1
    );
    let catalog = prompt
        .system_prompt
        .split_once("### Python functions inside `exec`")
        .expect("exec catalog")
        .1;
    assert!(catalog.lines().any(|l| l == "structured() -> dict"));
    assert!(catalog.lines().any(|l| l == "unsigned(**kwargs) -> object"));
    assert!(catalog.lines().any(|l| l == "union(**kwargs) -> object"));
    assert!(catalog.lines().any(|l| l == "streamed(**kwargs) -> object"));
    for name in ["direct", "image", "scalar", "hidden", "exec"] {
        assert!(!catalog.lines().any(|l| l.starts_with(&format!("{name}("))));
    }
    let code = r#"
for name in ['direct', 'image', 'scalar', 'hidden', 'exec']:
    try:
        import_tool('functions', name)
        assert False, name
    except RuntimeError:
        pass
structured = tools.structured
print('bound', end='')
"#;
    assert_snippet(&mut h, &prompt, code, "bound");
    h.shutdown().expect("shutdown");
}

#[test]
fn unhinted_extension_alias_routes_kwargs_progress_and_result() {
    for mode in [Codemode::Hybrid, Codemode::ExecOnly] {
        let state = TempDir::new().expect("test state");
        let mut h = quiet_provider_harness(state.path()).expect("harness");
        enable_worker(&mut h, mode);
        let sink = connect_ready_configured_extension(
            &mut h,
            "lookup",
            "lookup",
            tau_proto::ClientKind::Tool,
        );
        let owner = crate::test_connection_id("lookup");
        let first = start_exec_prompt(&mut h, true);
        h.handle_provider_response_finished(provider_text_response(
            &first.agent_prompt_id,
            first.agent_id.clone(),
            "ready",
        ))
        .expect("finish first prompt");
        let mut tool = shared_test_tool_spec("lookup_impl");
        tool.model_visible_name = Some(ToolName::new("find_item"));
        tool.parameters = Some(serde_json::json!({
            "type":"object", "properties":{"key":{"type":"string"}},
            "required":["key"], "additionalProperties":false
        }));
        h.handle_extension_event_inner(
            &owner,
            Event::ToolRegistrationDeclared(tau_proto::ToolRegistrationDeclared {
                tool,
                tool_group: None,
                prompt_fragment: None,
            }),
        )
        .expect("register");
        h.dispatch_prompt_for_agent(
            &first.agent_id,
            PendingPrompt::user("use the new tool".into()),
        )
        .expect("dispatch");
        let prompt = read_nth_prompt_created(&h, 1);
        assert_eq!(prompt.system_prompt, first.system_prompt);
        assert_eq!(prompt.tools, first.tools);
        let line = "find_item(*, key: str) -> object";
        let updates = prompt
            .context
            .flatten()
            .iter()
            .filter_map(text_part)
            .filter(|text| text.contains("<tool_availability"))
            .map(str::to_owned)
            .collect::<Vec<_>>();
        assert_eq!(updates.len(), 1);
        if mode == Codemode::Hybrid {
            assert!(updates[0].contains(line));
        } else {
            assert!(updates[0].contains("Exec family find changed"));
            assert!(!updates[0].contains(line));
            let outer = ToolCallId::new("discovery");
            h.prompt_coordination
                .prompt_runtime
                .record_tool_call_prompt(outer.clone(), prompt.agent_prompt_id.clone());
            assert_eq!(h.discover(&prompt.agent_id, &outer, "find"), line);
        }
        assert!(!updates[0].contains("lookup_impl"));
        assert_eq!(updates[0].contains("direct tool"), mode == Codemode::Hybrid);
        let code = r#"
f = tools.find_item
child = f(key='data')
assert (await next_update(child.handle))['update']['message'] == 'searching'
print((await child)['answer'], end='')
"#;
        batch(&mut h, &prompt, &[("outer", "main", code)]);
        let started = loop {
            callback(&mut h);
            let frames = sink.lock().expect("frames");
            if let Some(started) =
                frames
                    .iter()
                    .find_map(|routed| match peel_inner_event(&routed.frame) {
                        Some(Event::ToolStarted(s)) if s.tool_name.as_str() == "lookup_impl" => {
                            Some(s.clone())
                        }
                        _ => None,
                    })
            {
                break started;
            }
        };
        assert_eq!(
            started.arguments,
            tau_proto::json_to_cbor(&serde_json::json!({"key":"data"}))
        );
        let id = started.call_id.as_str();
        h.handle_extension_event_inner(
            &owner,
            Event::ToolProgressReported(tool_progress(id, "lookup_impl", "searching")),
        )
        .expect("progress");
        let mut result = final_tool_result(id, "lookup_impl", "");
        result.result = tau_proto::ToolOutput::new()
            .data(tau_proto::json_to_cbor(
                &serde_json::json!({"answer":"found"}),
            ))
            .into_cbor()
            .expect("structured result");
        h.handle_extension_event_inner(&owner, Event::ToolResultReported(result))
            .expect("result");
        assert_snippet_result(&mut h, "found");
        h.shutdown().expect("shutdown");
    }
}

fn assert_snippet(h: &mut Harness, prompt: &AgentPromptCreated, code: &str, expected: &str) {
    batch(h, prompt, &[("outer", "main", code)]);
    assert_snippet_result(h, expected);
}

fn assert_snippet_result(h: &mut Harness, expected: &str) {
    assert_eq!(snippet_result(h).as_text(), Some(expected));
}

fn snippet_result(h: &mut Harness) -> CborValue {
    snippet_result_for(h, "outer")
}

/// Type checking uses the same exec declaration the model saw, even when
/// custom text would be repairable under the structured schema.
#[test]
fn exec_rejects_mismatched_call_type_before_repair() {
    use tau_proto::ToolType::{Custom, Function};
    for (declared, supplied) in [(Custom, Function), (Function, Custom)] {
        let dir = TempDir::new().expect("test state");
        let mut h = quiet_provider_harness(dir.path()).expect("harness");
        enable_worker(&mut h, Codemode::ExecOnly);
        if declared == Custom {
            for model in h.provider_runtime.model_info.values_mut() {
                model.supported_tool_types.push(Custom);
            }
        }
        let prompt = start_exec_prompt(&mut h, true);
        let spec = prompt
            .tools
            .iter()
            .find(|s| s.name.as_str() == "exec")
            .expect("exec");
        assert_eq!(spec.tool_type, declared);
        let args = serde_json::json!({"code":"42"});
        let arguments = if supplied == Custom {
            CborValue::Text(args.to_string())
        } else {
            tau_proto::json_to_cbor(&args)
        };
        let mut response = provider_tool_response(&prompt, "wrong-type", "exec", arguments);
        let ContextItem::ToolCall(call) = &mut response.output_items[0] else {
            unreachable!()
        };
        call.tool_type = supplied;
        h.handle_provider_response_finished(response)
            .expect("handle");
        let mut errors = Vec::new();
        for event in event_log_events(&h) {
            match event {
                Event::ToolStarted(start) if start.call_id.as_str() == "wrong-type" => {
                    panic!("dispatched mismatched exec")
                }
                Event::ProviderToolError(error) if error.call_id.as_str() == "wrong-type" => {
                    errors.push(error)
                }
                _ => {}
            }
        }
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].tool_type, supplied);
        assert!(errors[0].message.contains("wrong call type"));
        h.shutdown().expect("shutdown");
    }
}

/// Existing snippet assertions compare Python output independently of the log.
fn snippet_result_for(h: &mut Harness, call_id: &str) -> CborValue {
    let mut result = snippet_with_log(h, call_id);
    if let CborValue::Text(text) = &mut result
        && let Some(index) = text.rfind("\n\ncall-trace:\n")
    {
        text.truncate(index);
    }
    result
}

fn snippet_with_log(h: &mut Harness, call_id: &str) -> CborValue {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(result) = event_log_events(h).into_iter().find_map(|e| match e {
            Event::ProviderToolResult(r) if r.call_id.as_str() == call_id => Some(r.result),
            Event::ProviderToolError(e) if e.call_id.as_str() == call_id => {
                panic!("snippet failed: {}", e.message)
            }
            _ => None,
        }) {
            return result;
        }
        let event = h.recv_event_until(deadline).expect("exec completion");
        h.handle_runtime_event(event, &mut 0)
            .expect("runtime ingress");
    }
}

fn batch(h: &mut Harness, prompt: &AgentPromptCreated, items: &[(&str, &str, &str)]) {
    let raw = prompt
        .tools
        .iter()
        .any(|spec| spec.name.as_str() == "exec" && spec.tool_type == tau_proto::ToolType::Custom);
    let mut calls = items.iter().map(|(id, vm, code)| {
        let mut response = provider_tool_response(
            prompt,
            id,
            "exec",
            tau_proto::json_to_cbor(&serde_json::json!({"vm_id": vm, "code": code})),
        );
        if raw && let ContextItem::ToolCall(call) = &mut response.output_items[0] {
            call.tool_type = tau_proto::ToolType::Custom;
            let prefix = if prompt.tools.iter().any(|spec| spec.name.as_str()=="exec" && matches!(&spec.format, Some(tau_proto::ToolFormat::Grammar{definition,..}) if definition.contains("; tau:"))) { ";" } else { "#" };
            call.arguments = CborValue::Text(format!("{prefix} tau: {{\"vm_id\":\"{vm}\"}}\n{code}"));
        }
        response
    });
    let mut response = calls.next().expect("nonempty response");
    response
        .output_items
        .extend(calls.flat_map(|c| c.output_items));
    h.handle_provider_response_finished(response)
        .expect("dispatch tool calls");
}

fn drive(h: &mut Harness, count: usize) {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut completed = 0;
    while completed < count {
        let event = h
            .runtime_io
            .rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("exec completion");
        if let HarnessEvent::Command(cmd) = event {
            completed += usize::from(matches!(
                cmd,
                crate::event::HarnessCommand::ExecCompleted(_)
            ));
            h.handle_harness_command(cmd).expect("command");
        }
    }
}

#[test]
fn switching_to_a_function_only_model_projects_raw_exec_without_rewriting_history() {
    let td = TempDir::new().expect("directory");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    enable_worker(&mut h, Codemode::Hybrid);
    let source: tau_proto::ModelId = "test/model".into();
    let destination: tau_proto::ModelId = "public/model".into();
    h.provider_runtime
        .model_info
        .get_mut(&source)
        .expect("source")
        .supported_tool_types
        .push(tau_proto::ToolType::Custom);
    let prompt = start_exec_prompt(&mut h, true);
    assert_eq!(prompt.model, source);
    let mut info = h.provider_runtime.model_info[&source].clone();
    info.id = destination.clone();
    info.supported_tool_types = vec![tau_proto::ToolType::Function];
    h.provider_runtime
        .model_info
        .insert(destination.clone(), info);
    let owner = h.provider_runtime.model_routes[&source].clone();
    h.provider_runtime
        .model_routes
        .insert(destination.clone(), owner);
    h.provider_runtime
        .available_models
        .push(destination.clone());
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let code = "# tau: {\"vm_id\":\"state\",\"monitor\":true}\n42";
    let mut response =
        provider_tool_response(&prompt, "outer", "exec", CborValue::Text(code.into()));
    let ContextItem::ToolCall(call) = &mut response.output_items[0] else {
        unreachable!()
    };
    call.tool_type = tau_proto::ToolType::Custom;
    h.handle_provider_response_finished(response)
        .expect("raw monitor");
    drive(&mut h, 1);
    let mut previous = read_nth_prompt_created(&h, 1);
    // Simulate the registration state after a restart without code mode.
    h.config.accepted_harness_settings.startup.codemode = Codemode::Disabled.into();
    assert!(
        h.tool_routing
            .registry
            .unregister(crate::harness::harness_connection_id(), "exec")
    );
    h.install_internal_tool_handlers(Vec::new());
    assert!(!h.has_internal_capability("exec"));
    for (index, model, expected) in [
        (2, destination, tau_proto::ToolType::Function),
        (3, source, tau_proto::ToolType::Custom),
    ] {
        h.handle_provider_response_finished(provider_text_response(
            &previous.agent_prompt_id,
            previous.agent_id,
            "done",
        ))
        .expect("finish");
        h.handle_ui_agent_model_select(
            crate::harness::harness_connection_id(),
            tau_proto::UiAgentModelSelect {
                session_id: test_session_id("s1"),
                target_agent_id: Some(agent_id.clone()),
                model: model.clone(),
            },
        )
        .expect("switch");
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("continue".to_owned()))
            .expect("dispatch");
        previous = read_nth_prompt_created(&h, index);
        assert_eq!(previous.model, model);
        assert!(
            !previous
                .tools
                .iter()
                .any(|spec| spec.name.as_str() == "exec")
        );
        let items = previous.context.flatten();
        let call = items
            .iter()
            .find_map(|item| match item {
                ContextItem::ToolCall(c) if c.name.as_str() == "exec" => Some(c),
                _ => None,
            })
            .expect("call");
        assert_eq!(call.tool_type, expected);
        if expected == tau_proto::ToolType::Function {
            assert_eq!(
                tau_proto::cbor_bool_field(&call.arguments, "monitor"),
                Some(true)
            );
            assert_eq!(
                tau_proto::cbor_text_field(&call.arguments, "vm_id").as_deref(),
                Some("state")
            );
            assert_eq!(
                tau_proto::cbor_text_field(&call.arguments, "code").as_deref(),
                Some(code)
            );
        } else {
            assert_eq!(call.arguments.as_text(), Some(code));
        }
        assert!(items.iter().any(|item| matches!(item, ContextItem::ToolResult(r) if r.call_id==call.call_id && r.tool_type == expected)));
    }
    h.shutdown().expect("shutdown");
}

#[test]
fn named_exec_dispatches_real_worker_retains_globals_and_isolates_other_names() {
    let td = TempDir::new().expect("test directory");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    enable_worker(&mut h, Codemode::Hybrid);
    for model in h.provider_runtime.model_info.values_mut() {
        model.supported_tool_types.push(tau_proto::ToolType::Custom);
    }
    let prompt = start_exec_prompt(&mut h, true);
    assert!(prompt.tools.iter().any(|spec| spec.name.as_str() == "exec"
        && spec.tool_type == tau_proto::ToolType::Custom
        && spec.parameters.is_none()));
    batch(
        &mut h,
        &prompt,
        &[
            (
                "one",
                "main",
                "state = 40\nprint('ready')\nprint(state, end='')",
            ),
            ("two", "main", "print(state + 2, end='')"),
            ("other", "separate", "state"),
        ],
    );
    drive(&mut h, 3);
    for (id, expected) in [("one", "ready\n40"), ("two", "42")] {
        assert!(event_log_contains_any_source(
            &h,
            |e| matches!(e, Event::ProviderToolResult(r) if r.call_id.as_str() == id && r.result == CborValue::Text(expected.into()))
        ));
    }
    assert!(event_log_contains_any_source(
        &h,
        |e| matches!(e, Event::ProviderToolError(r) if r.call_id.as_str() == "other" && r.message.contains("state"))
    ));
    h.shutdown().expect("shutdown");
}

#[test]
fn exec_requires_an_explicit_tool_grant() {
    let td = TempDir::new().expect("test directory");
    let (mut h, prompt) = setup(td.path(), false);
    assert!(
        !prompt
            .system_prompt
            .contains("### Python functions inside `exec`")
    );
    assert!(!prompt.system_prompt.contains("Prefer `exec`"));
    batch(&mut h, &prompt, &[("one", "main", "print(123)")]);
    assert!(event_log_contains_any_source(
        &h,
        |e| matches!(e, Event::ProviderToolError(r) if r.call_id.as_str() == "one")
    ));
    assert!(!event_log_contains_any_source(
        &h,
        |e| matches!(e, Event::ToolStarted(r) if r.call_id.as_str() == "one")
    ));
    h.shutdown().expect("shutdown");
}

fn callback(h: &mut Harness) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let evt = h.recv_event_until(deadline).expect("worker callback");
        let found = matches!(
            evt,
            HarnessEvent::Command(crate::event::HarnessCommand::ExecCallback(_))
        );
        assert!(
            !matches!(
                evt,
                HarnessEvent::Command(crate::event::HarnessCommand::ExecCompleted(_))
            ),
            "worker returned before expected callback"
        );
        h.handle_runtime_event(evt, &mut 0)
            .expect("runtime ingress");
        if found {
            return;
        }
    }
}

fn nested_calls(h: &Harness, outer: &str, tool: &str) -> Vec<ToolCallId> {
    event_log_events(h)
        .into_iter()
        .filter_map(|event| match event {
            Event::ToolStarted(started)
                if started.tool_name.as_str() == tool
                    && started.parent_call_id.as_ref().map(ToolCallId::as_str) == Some(outer) =>
            {
                Some(started.call_id)
            }
            _ => None,
        })
        .collect()
}

#[test]
fn ordered_extension_results_are_independent_of_update_delivery() {
    let td = TempDir::new().expect("test directory");
    let (mut h, prompt) = setup(td.path(), true);
    let code = r#"
a = tools.streamed()
b = tools.streamed()
c = tools.streamed()
d = tools.streamed()
large = tools.streamed()
ordinary = tools.streamed()
assert (await next_update(a.handle))['update'] == {'text': 'first', 'sequence': 0, 'omitted_bytes': 2}
assert await a == 'bounded aggregate'
assert await b == {'count': 9}
assert await next_update(c.handle) is None
assert await c == 'complete'
assert 'missing aggregate' in (await d).message
assert 'retention limit' in (await large).message
assert await ordinary == {'kind': 'tool_output', 'body': 'preview', 'payload': 42}
print('independent terminals', end='')
"#;
    batch(&mut h, &prompt, &[("outer", "main", code)]);
    for _ in 0..7 {
        callback(&mut h);
    }
    let [a, b, c, d, large, ordinary]: [ToolCallId; 6] = nested_calls(&h, "outer", "streamed")
        .try_into()
        .expect("six starts");
    let owner = crate::test_connection_id("nested-owner");
    let update = |call: &ToolCallId, sequence, text: &str| {
        Event::ToolOutputReported(tau_proto::ToolOutputReport {
            call_id: call.clone(),
            tool_name: ToolName::new("streamed"),
            sequence,
            text: text.into(),
            omitted_bytes: 2,
        })
    };
    h.handle_extension_event_inner(&owner, update(&a, 1, "gap"))
        .expect("gap");
    h.handle_extension_event_inner(&owner, update(&a, 0, "first"))
        .expect("update");
    callback(&mut h);
    for call in [&b, &d, &ordinary] {
        h.handle_extension_event_inner(&owner, update(call, 0, "unconsumed"))
            .expect("update");
    }
    use tau_proto::ToolOutput;
    for (call, output) in [
        (
            a,
            ToolOutput::new()
                .body("bounded aggregate")
                .stream_tail("tail"),
        ),
        (
            b,
            ToolOutput::new()
                .body("tail")
                .data(tau_proto::json_to_cbor(&serde_json::json!({"count":9}))),
        ),
        (c, ToolOutput::new().body("complete").stream_tail("")),
        (d, ToolOutput::new().body("only a tail")),
        (
            large,
            ToolOutput::new()
                .body("x".repeat(1024 * 1024 + 1))
                .stream_tail(""),
        ),
    ] {
        let mut result = final_tool_result(call.as_str(), "streamed", "");
        result.result = output.into_cbor().expect("tool output");
        h.handle_extension_event_inner(&owner, Event::ToolResultReported(result))
            .expect("terminal");
    }
    let mut result = final_tool_result(ordinary.as_str(), "streamed", "");
    result.result = tau_proto::json_to_cbor(
        &serde_json::json!({"kind":"tool_output","body":"preview","payload":42}),
    );
    h.handle_extension_event_inner(&owner, Event::ToolResultReported(result))
        .expect("ordinary terminal");
    assert_snippet_result(&mut h, "independent terminals");
    assert!(!session_debug(&td).contains("unconsumed"));
    h.shutdown().expect("shutdown");
}

#[test]
fn parked_nested_terminal_wins_over_owner_disconnect() {
    for failed in [false, true] {
        let td = TempDir::new().expect("test directory");
        let (mut h, prompt) = setup(td.path(), true);
        let code = if failed {
            "assert (await tools.shell_fixture()).message == 'fixture failure'\nprint('won', end='')"
        } else {
            "assert (await tools.shell_fixture())['body'] == 'complete'\nprint('won', end='')"
        };
        batch(&mut h, &prompt, &[("outer", "main", code)]);
        callback(&mut h);
        callback(&mut h);
        let [call]: [ToolCallId; 1] = nested_calls(&h, "outer", "shell_fixture")
            .try_into()
            .expect("nested shell start");
        connect_test_tool(&mut h, "interceptor");
        h.handle_extension_event(
            "interceptor",
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(if failed {
                    tau_proto::EventName::PROVIDER_TOOL_ERROR
                } else {
                    tau_proto::EventName::PROVIDER_TOOL_RESULT
                })],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("intercept canonical");
        let report = if failed {
            Event::ToolErrorReported(tool_error(
                call.as_str(),
                "shell_fixture",
                "fixture failure",
            ))
        } else {
            let mut result = final_tool_result(call.as_str(), "shell_fixture", "");
            result.result = tau_proto::ToolOutput::new()
                .body("complete")
                .stream_tail("")
                .shell_process_facts(tau_proto::ShellProcessFacts::exited(0))
                .into_cbor()
                .expect("valid shell result");
            Event::ToolResultReported(result)
        };
        let owner = crate::test_connection_id("nested-owner");
        h.handle_extension_event_inner(&owner, report)
            .expect("park terminal");
        h.handle_disconnect(&owner);
        assert!(
            h.runtime_io
                .publication
                .disconnect_terminals
                .contains(&call)
        );
        h.handle_extension_event(
            "interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(None),
            })),
        )
        .expect("pass terminal");
        assert!(h.runtime_io.publication.pending_intercept.is_none());
        assert!(
            !h.runtime_io
                .publication
                .disconnect_terminals
                .contains(&call)
        );
        let facts: Vec<_> = event_log_events(&h)
            .into_iter()
            .filter_map(|event| match event {
                Event::ProviderToolResult(r) if r.call_id == call => Some("result"),
                Event::ToolResultDisplay(r) if r.call_id == call => Some("display"),
                Event::ProviderToolError(e) if e.call_id == call => Some("error"),
                Event::ToolError(e) if e.call_id == call => Some("failure"),
                _ => None,
            })
            .collect();
        assert_eq!(
            facts,
            if failed {
                ["error", "failure"]
            } else {
                ["result", "display"]
            }
        );
        h.handle_disconnect(&crate::test_connection_id("interceptor"));
        assert_snippet_result(&mut h, "won");
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn nested_shell_progress_then_await_projects_the_full_capture() {
    let td = TempDir::new().expect("test directory");
    let (mut h, prompt) = setup(td.path(), true);
    let code = r#"
handle = tools.shell_fixture()
event = await next_update(handle.handle)
assert event['update'] == {'text': 'out first\n', 'sequence': 0, 'omitted_bytes': 0}, event
result = await handle
assert result['shell_process_facts']['exit_code'] == 5, result
assert result['body'] == 'out first\n' + ('\x1b' * 14000) + 'err tail\n'
assert result['stdout'] == 'first\n' + ('\x1b' * 14000)
assert result['stderr'] == 'replacement\n'
assert result['valid_utf8'] and not result['truncated']
assert 'data' not in result
print('stream then aggregate', end='')
"#;
    batch(&mut h, &prompt, &[("outer", "main", code)]);
    callback(&mut h);
    callback(&mut h);
    let [call]: [ToolCallId; 1] = nested_calls(&h, "outer", "shell_fixture")
        .try_into()
        .expect("nested shell start");
    let owner = crate::test_connection_id("nested-owner");
    // Use a controlled real protocol report rather than waiting for the shell
    // producer's live batching cadence.
    h.handle_extension_event_inner(
        &owner,
        Event::ToolOutputReported(tau_proto::ToolOutputReport {
            call_id: call.clone(),
            tool_name: ToolName::new("shell_fixture"),
            sequence: 0,
            text: "out first\n".into(),
            omitted_bytes: 0,
        }),
    )
    .expect("report ordered shell text");
    callback(&mut h);
    let mut result = final_tool_result(call.as_str(), "shell_fixture", "");
    result.result = tau_proto::ToolOutput::new()
        .body(format!("out first\n{}err tail\n", "\x1b".repeat(14000)))
        .stream_tail(format!("{}err tail\n", "\x1b".repeat(7000)))
        .shell_capture(tau_proto::ShellCapture {
            stdout: format!("first\n{}", "\x1b".repeat(14000)),
            stderr: "tail\n".into(),
            valid_utf8: true,
            truncated: false,
        })
        .shell_process_facts(
            tau_proto::ShellProcessFacts::new(
                tau_proto::ShellTerminationReason::Exit,
                Some(5),
                None,
            )
            .expect("shell process status"),
        )
        .into_cbor()
        .expect("valid shell result");
    let [first, second] = [("interceptor", 0), ("downstream", 1)].map(|(name, priority)| {
        let sink = connect_test_tool(&mut h, name);
        h.handle_extension_event(
            name,
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(
                    tau_proto::EventName::TOOL_RESULT_REPORTED,
                )],
                priority: InterceptionPriority::new(priority),
            })),
        )
        .expect("intercept reports");
        move || {
            sink.lock()
                .expect("sink")
                .drain(..)
                .find_map(|frame| match frame.frame {
                    tau_proto::HarnessOutputMessage::InterceptRequest(request) => {
                        Some(*request.event)
                    }
                    _ => None,
                })
        }
    });
    for drop_report in [true, false] {
        h.handle_extension_event_inner(&owner, Event::ToolResultReported(result.clone()))
            .expect("report shell terminal");
        let mut complete = first().expect("first interceptor sees the report");
        let Event::ToolResultReported(report) = &mut complete else {
            unreachable!()
        };
        assert_eq!(report.result, result.result);
        let output = tau_proto::ToolOutput::from_cbor(&report.result).expect("complete output");
        assert!(output.aggregate_text().starts_with("out first\n"));
        assert!(!output.body_text().contains("out first"));
        let mut streams: tau_proto::ShellCapture =
            tau_proto::cbor_field(&report.result, "shell_capture")
                .expect("split capture")
                .deserialized()
                .expect("typed streams");
        assert_eq!(streams.stderr, "tail\n");
        let action = if drop_report {
            InterceptAction::Drop
        } else {
            streams.stderr = "replacement\n".into();
            report.result = output
                .shell_capture(streams)
                .into_cbor()
                .expect("replacement");
            InterceptAction::Pass(Some(Box::new(complete.clone())))
        };
        h.handle_extension_event(
            "interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply { action })),
        )
        .expect("resolve intercept");
        if drop_report {
            assert!(second().is_none());
            continue;
        }
        assert_eq!(second(), Some(complete));
        h.handle_extension_event(
            "downstream",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(None),
            })),
        )
        .expect("pass complete replacement");
    }
    assert_snippet_result(&mut h, "stream then aggregate");
    h.shutdown().expect("shutdown");
}

#[test]
fn nested_await_uses_capture_even_with_empty_tail_and_rejects_missing_capture() {
    let td = TempDir::new().expect("test directory");
    let (mut h, prompt) = setup(td.path(), true);
    let code = r#"
good = tools.shell_fixture()
bad = tools.shell_fixture()
legacy = await good
assert legacy['body'] == 'complete'
assert 'stdout' not in legacy and 'stderr' not in legacy
assert 'missing aggregate' in (await bad).message
print('terminal views', end='')
"#;
    batch(&mut h, &prompt, &[("outer", "main", code)]);
    for _ in 0..3 {
        callback(&mut h);
    }
    let [good, bad]: [ToolCallId; 2] = nested_calls(&h, "outer", "shell_fixture")
        .try_into()
        .expect("two starts");
    let owner = crate::test_connection_id("nested-owner");
    h.handle_extension_event_inner(
        &owner,
        Event::ToolOutputReported(tau_proto::ToolOutputReport {
            call_id: bad.clone(),
            tool_name: ToolName::new("shell_fixture"),
            sequence: 0,
            text: "earlier".into(),
            omitted_bytes: 0,
        }),
    )
    .expect("unselected update");
    h.handle_extension_event_inner(
        &owner,
        Event::ToolResultReported(final_tool_result(
            bad.as_str(),
            "shell_fixture",
            "only tail",
        )),
    )
    .expect("missing aggregate");
    let mut result = final_tool_result(good.as_str(), "shell_fixture", "");
    result.result = tau_proto::ToolOutput::new()
        .body("complete")
        .stream_tail("")
        .shell_process_facts(tau_proto::ShellProcessFacts::exited(0))
        .into_cbor()
        .expect("empty terminal tail");
    h.handle_extension_event_inner(&owner, Event::ToolResultReported(result))
        .expect("complete result");
    assert_snippet_result(&mut h, "terminal views");
    h.shutdown().expect("shutdown");
}

#[test]
fn nested_gather_preserves_mixed_outcomes_in_requested_order() {
    let td = TempDir::new().expect("test directory");
    let (mut h, prompt) = setup(td.path(), true);
    let code = r#"
import asyncio
good = tools.structured()
failed = tools.structured()
empty = tools.structured()
failure, nothing, value = await asyncio.gather(failed, empty, good)
assert isinstance(failure, ToolError) and not failure.cancelled, failure
assert failure.message == 'fixture failure' and failure.details == {'code': 7}, failure
assert nothing is None and recall(3) is None, nothing
failure.details["code"] = 9
snapshot = recall(id=failed.handle)
assert isinstance(snapshot, ToolError) and snapshot.details == {"code": 7}
assert recall(1) == value
assert value == 'completed out of order', value
print('mixed results', end='')
"#;
    batch(&mut h, &prompt, &[("outer", "main", code)]);
    for _ in 0..4 {
        callback(&mut h);
    }
    let [good, failed, empty]: [ToolCallId; 3] = nested_calls(&h, "outer", "structured")
        .try_into()
        .expect("all three calls started before wait");
    let owner = crate::test_connection_id("nested-owner");
    h.handle_extension_event_inner(
        &owner,
        Event::ToolProgressReported(tool_progress(
            failed.as_str(),
            "structured",
            "still running",
        )),
    )
    .expect("report progress while wait is parked");
    let mut null_result = final_tool_result(empty.as_str(), "structured", "");
    null_result.result = CborValue::Null;
    let mut error = tool_error(failed.as_str(), "structured", "fixture failure");
    error.details = Some(tau_proto::json_to_cbor(&serde_json::json!({"code":7})));
    for event in [
        Event::ToolResultReported(final_tool_result(
            good.as_str(),
            "structured",
            "completed out of order",
        )),
        Event::ToolResultReported(null_result),
        Event::ToolErrorReported(error),
    ] {
        h.handle_extension_event_inner(&owner, event)
            .expect("report terminal");
    }
    assert_eq!(
        snippet_with_log(&mut h, "outer").as_text(),
        Some(
            "mixed results\n\ncall-trace:\n1 structured ok\n2 structured err: fixture failure\n3 structured ok"
        )
    );
    let debug = session_debug(&td);
    assert!(!debug.contains("still running"));
    assert!(!debug.contains("tool.error_reported"));
    h.shutdown().expect("shutdown");
}

#[test]
fn nested_gather_retains_terminals_before_and_during_vm_idle() {
    let td = TempDir::new().expect("test directory");
    let (mut h, prompt) = setup(td.path(), true);
    batch(
        &mut h,
        &prompt,
        &[(
            "launch",
            "main",
            "early = tools.structured()\nlate = tools.structured()\nprint('launched', end='')",
        )],
    );
    callback(&mut h);
    callback(&mut h);
    let [early, late]: [ToolCallId; 2] = nested_calls(&h, "launch", "structured")
        .try_into()
        .expect("both nested calls launched");
    let owner = crate::test_connection_id("nested-owner");
    h.handle_extension_event_inner(
        &owner,
        Event::ToolResultReported(final_tool_result(early.as_str(), "structured", "before")),
    )
    .expect("complete before the launch snippet settles");
    drive(&mut h, 1);
    assert!(event_log_contains_any_source(
        &h,
        |e| matches!(e, Event::ProviderToolResult(r) if r.call_id.as_str() == "launch"
            && r.result == CborValue::Text("launched\n\ncall-trace:\n1 structured ok\n2 structured pending".into()))
    ));
    h.handle_extension_event_inner(
        &owner,
        Event::ToolResultReported(final_tool_result(late.as_str(), "structured", "during")),
    )
    .expect("complete after the VM goes idle");
    let continuation = read_nth_prompt_created(&h, 1);
    batch(
        &mut h,
        &continuation,
        &[(
            "outer",
            "main",
            r#"
import asyncio
assert recall(2) == "during" and len(pending_calls()) == 2
values = await asyncio.gather(late, early)
print('/'.join(values), end='')
"#,
        )],
    );
    assert_eq!(
        snippet_with_log(&mut h, "outer").as_text(),
        Some("during/before\n\ncall-trace:\n2 structured ok")
    );
    h.shutdown().expect("shutdown");
}

#[test]
fn first_completed_leaves_the_slow_operation_available_to_a_later_snippet() {
    let td = TempDir::new().expect("test directory");
    let (mut h, prompt) = setup(td.path(), true);
    let code = r#"
import asyncio
slow = tools.structured()
fast = tools.structured()
slow_task = asyncio.create_task(slow)
fast_task = asyncio.create_task(fast)
done, pending = await asyncio.wait([slow_task, fast_task], return_when=asyncio.FIRST_COMPLETED)
assert fast_task in done and len(done) == 1
assert slow_task in pending and len(pending) == 1
print(await fast_task, end='')
"#;
    batch(&mut h, &prompt, &[("race", "main", code)]);
    for _ in 0..3 {
        callback(&mut h);
    }
    let [slow, fast]: [ToolCallId; 2] = nested_calls(&h, "race", "structured")
        .try_into()
        .expect("both calls started before either completed");
    let owner = crate::test_connection_id("nested-owner");
    h.handle_extension_event_inner(
        &owner,
        Event::ToolResultReported(final_tool_result(fast.as_str(), "structured", "fast wins")),
    )
    .expect("finish only the second call");
    assert_eq!(
        snippet_result_for(&mut h, "race").as_text(),
        Some("fast wins")
    );

    let continuation = read_nth_prompt_created(&h, 1);
    let code = r#"
recoverable = pending_calls()
assert len(recoverable) == 1 and recoverable[0] is slow
assert await fast == 'fast wins'
print(await recoverable[0], end='')
"#;
    batch(&mut h, &continuation, &[("outer", "main", code)]);
    callback(&mut h);
    callback(&mut h);
    h.handle_extension_event_inner(
        &owner,
        Event::ToolResultReported(final_tool_result(
            slow.as_str(),
            "structured",
            "slow follows",
        )),
    )
    .expect("finish the call inherited by the successor");
    assert_snippet_result(&mut h, "slow follows");
    assert!(nested_calls(&h, "outer", "structured").is_empty());
    h.shutdown().expect("shutdown");
}

#[test]
fn nested_batch_survives_queued_handoff_and_reverse_completion() {
    let td = TempDir::new().expect("test directory");
    let (mut h, prompt) = setup(td.path(), true);
    batch(
        &mut h,
        &prompt,
        &[
            (
                "launch",
                "main",
                "calls=[tools.structured() for _ in range(32)]",
            ),
            (
                "outer",
                "main",
                "import asyncio\nassert await asyncio.gather(*calls) == list(range(32))\nprint('joined batch', end='')",
            ),
        ],
    );
    // The successor parks before any producer is released, and the handle it
    // needs first completes last.
    drive(&mut h, 1);
    callback(&mut h);
    let calls = nested_calls(&h, "launch", "structured");
    assert_eq!(calls.len(), 32);
    for (n, id) in calls.iter().enumerate().rev() {
        let mut result = final_tool_result(id.as_str(), "structured", "");
        result.result = CborValue::from(n as u64);
        h.handle_extension_event_inner(
            &crate::test_connection_id("nested-owner"),
            Event::ToolResultReported(result),
        )
        .expect("release nested call");
    }
    assert_snippet_result(&mut h, "joined batch");
    h.shutdown().expect("shutdown");
}

#[test]
fn same_vm_followups_wait_for_the_snippet_not_the_nested_call() {
    for await_in_launcher in [true, false] {
        let td = TempDir::new().expect("test directory");
        let (mut h, prompt) = setup(td.path(), true);
        let launch = if await_in_launcher {
            "phase = 'launching'\njob = tools.structured()\nassert await job == 'released'\nphase = 'ready'"
        } else {
            "job = tools.structured()\nphase = 'ready'\nprint('detached', end='')"
        };
        batch(&mut h, &prompt, &[("launch", "main", launch)]);
        if await_in_launcher {
            callback(&mut h); // Start the child.
            callback(&mut h); // Park on its result.
            // Open the provider continuation while the worker is parked.
            // Advance only the background clock; the child remains blocked by
            // the fixture.
            let deadline = h.next_provisional_background_deadline().expect("fallback");
            h.process_background_deadlines_at(deadline);
            assert!(event_log_contains_any_source(&h, |e| matches!(e,
                Event::ProviderToolResult(r) if r.call_id.as_str() == "launch"
                    && r.kind == tau_proto::ToolResultKind::BackgroundPlaceholder
            )));
        } else {
            assert_eq!(
                snippet_result_for(&mut h, "launch").as_text(),
                Some("detached")
            );
        }
        let [child]: [ToolCallId; 1] = nested_calls(&h, "launch", "structured")
            .try_into()
            .expect("one fixture child");
        let continuation = read_nth_prompt_created(&h, 1);
        batch(
            &mut h,
            &continuation,
            &[
                (
                    "first",
                    "main",
                    "assert phase == 'ready'\nphase = 'first'\nprint('first', end='')",
                ),
                (
                    "second",
                    "main",
                    "assert phase == 'first'\nphase = 'second'\nprint('second', end='')",
                ),
                ("control", "other", "print('other VM', end='')"),
            ],
        );
        assert_eq!(
            snippet_result_for(&mut h, "control").as_text(),
            Some("other VM"),
        );
        if await_in_launcher {
            assert!(!event_log_contains_any_source(&h, |e| match e {
                Event::ProviderToolResult(r) => matches!(r.call_id.as_str(), "first" | "second"),
                Event::ProviderToolError(r) => matches!(r.call_id.as_str(), "first" | "second"),
                _ => false,
            }));
        } else {
            assert_eq!(snippet_result_for(&mut h, "first").as_text(), Some("first"));
            assert_eq!(
                snippet_result_for(&mut h, "second").as_text(),
                Some("second")
            );
        }
        h.handle_extension_event_inner(
            &crate::test_connection_id("nested-owner"),
            Event::ToolResultReported(final_tool_result(child.as_str(), "structured", "released")),
        )
        .expect("release fixture child");
        if await_in_launcher {
            assert_eq!(snippet_result_for(&mut h, "first").as_text(), Some("first"));
            assert_eq!(
                snippet_result_for(&mut h, "second").as_text(),
                Some("second")
            );
        } else {
            let continuation = read_nth_prompt_created(&h, 2);
            assert_snippet(
                &mut h,
                &continuation,
                "print(await job, end='')",
                "released",
            );
        }
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn detached_nested_calls_keep_live_and_catchup_stats_active_until_settled() {
    use tau_proto::AgentTurnActivity::{Fetching, Idle, Manipulating};

    let td = TempDir::new().expect("test directory");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    enable_worker(&mut h, Codemode::Hybrid);
    connect_ready_configured_extension(
        &mut h,
        "nested-owner",
        "nested-owner",
        tau_proto::ClientKind::Tool,
    );
    let owner = crate::test_connection_id("nested-owner");
    h.tool_routing
        .registry
        .register(&owner, shared_test_tool_spec("change_fixture"));
    let mut fetch = shared_test_tool_spec("fetch_fixture");
    fetch
        .tags
        .push(tau_proto::ToolTag::new(tau_proto::TURN_DATA_FETCH_TOOL_TAG));
    h.tool_routing.registry.register(&owner, fetch);
    let live_name = "detached-stats";
    let live = connect_test_tool(&mut h, live_name);
    let selector = EventSelector::Exact(tau_proto::EventName::AGENT_STATS_UPDATED);
    h.complete_subscription(
        &crate::test_connection_id(live_name),
        Vec::new(),
        vec![selector.clone()],
    )
    .expect("live subscription");
    let prompt = start_exec_prompt(&mut h, true);
    let cid = ensure_test_user_agent(&mut h);
    batch(
        &mut h,
        &prompt,
        &[(
            "launch",
            "main",
            "change = tools.change_fixture()\nfetch = tools.fetch_fixture()\nprint('detached', end='')",
        )],
    );
    assert_eq!(
        snippet_result_for(&mut h, "launch").as_text(),
        Some("detached")
    );
    let [change]: [ToolCallId; 1] = nested_calls(&h, "launch", "change_fixture")
        .try_into()
        .expect("change call");
    assert_eq!(nested_calls(&h, "launch", "fetch_fixture").len(), 1);
    let continuation = read_nth_prompt_created(&h, 1);
    drain_stats_updated(&live);
    h.handle_provider_response_finished(provider_text_response(
        &continuation.agent_prompt_id,
        continuation.agent_id,
        "finished launching",
    ))
    .expect("finish provider response while both producers are pending");
    assert!(!h.agent_has_open_foreground_tool_round(&cid));
    let assert_stats = |h: &Harness, count, activity| {
        let current = h.agent_stats_snapshot(&cid).expect("current stats");
        let delivered = drain_stats_updated(&live).pop().expect("live stats");
        let roster = h
            .build_session_agent_list(
                &h.session_runtime.current_session_id,
                tau_proto::SessionAgentListScope::Current,
            )
            .expect("live roster");
        assert_eq!(
            (current.tools.in_flight, current.turn_activity),
            (count, activity)
        );
        assert_eq!(
            (delivered.tools.in_flight, delivered.turn_activity),
            (count, activity)
        );
        assert_eq!(
            roster
                .iter()
                .find(|entry| entry.agent_id == prompt.agent_id)
                .and_then(|entry| entry.turn_activity),
            Some(activity)
        );
    };
    assert_stats(&h, 2, Manipulating);

    // VM retirement does not settle calls held open by extension producers.
    h.runtime_io.codemode.retire_agent(&cid);
    h.handle_extension_event_inner(
        &owner,
        Event::ToolResultReported(final_tool_result(
            change.as_str(),
            "change_fixture",
            "changed",
        )),
    )
    .expect("settle first producer after VM retirement");
    assert_stats(&h, 1, Fetching);

    let late_name = "detached-stats-late";
    let late = connect_test_tool(&mut h, late_name);
    h.complete_subscription(
        &crate::test_connection_id(late_name),
        vec![selector.clone()],
        vec![selector],
    )
    .expect("late subscription");
    drive_harness_until_history_complete(&mut h);
    let caught_up = drain_stats_updated(&late).pop().expect("catch-up stats");
    assert_eq!(
        (caught_up.tools.in_flight, caught_up.turn_activity),
        (1, Fetching)
    );

    h.handle_disconnect(&owner);
    assert_stats(&h, 0, Idle);
    let settled = drain_stats_updated(&late)
        .pop()
        .expect("terminal stats after catch-up");
    assert_eq!((settled.tools.in_flight, settled.turn_activity), (0, Idle));
    h.shutdown().expect("shutdown");
}

#[test]
fn nested_capacity_returns_immediate_failures_without_starting_excess_calls() {
    let td = TempDir::new().expect("test directory");
    let (mut h, prompt) = setup(td.path(), true);
    h.runtime_io.codemode.set_nested_call_limit_for_test(2);
    assert_snippet(
        &mut h,
        &prompt,
        r#"
first = tools.structured()
second = tools.structured()
overflow_with_stream = tools.structured()
overflow = tools.structured()
assert len({first.handle, second.handle, overflow_with_stream.handle, overflow.handle}) == 4
assert await next_update(overflow_with_stream.handle) is None
for failure in [await overflow_with_stream, await overflow]:
    assert isinstance(failure, ToolError) and 'capacity' in failure.message, failure
print('capacity failures', end='')
"#,
        "capacity failures",
    );
    assert_eq!(
        snippet_with_log(&mut h, "outer").as_text(),
        Some(
            "capacity failures\n\ncall-trace:\n1..2 structured pending\n3..4 structured err: nested call capacity reached"
        )
    );
    // The two admitted calls deliberately have no terminal yet.
    assert_eq!(nested_calls(&h, "outer", "structured").len(), 2);
    h.shutdown().expect("shutdown");
}

#[test]
fn nested_stream_delivers_semantic_progress_without_ui_display() {
    let td = TempDir::new().expect("test directory");
    let (mut h, prompt) = setup(td.path(), true);
    let code = r#"
h = tools.structured()
first = await next_update(h.handle)
assert first['update']['message'] == 'indexing', first
assert 'display' not in first['update'], first
assert 'progress' not in first['update'], first
second = await next_update(h.handle)
assert second['update']['progress'] == {'current': 2, 'total': 3}, second
assert 'display' not in second['update'], second
assert await next_update(h.handle) is None
assert await h == 'finished'
assert await next_update(h.handle) is None
print('read progress and terminal', end='')
"#;
    batch(&mut h, &prompt, &[("outer", "main", code)]);
    callback(&mut h); // Call the structured tool.
    callback(&mut h); // Park the worker on its first progress read.
    let call_id = event_log_events(&h)
        .into_iter()
        .find_map(|event| match event {
            Event::ToolStarted(started) if started.tool_name.as_str() == "structured" => {
                Some(started.call_id)
            }
            _ => None,
        })
        .expect("inner call");
    let owner = crate::test_connection_id("nested-owner");
    let empty_progress = tau_proto::ProgressUpdate {
        current: None,
        total: None,
    };
    // UI-only bytes must not count toward the VM's 64 KiB projection budget.
    let large_display = "with progress ".repeat(5_000);
    for (label, message, progress) in [
        (
            "display only before",
            Some(""),
            Some(empty_progress.clone()),
        ),
        ("with message", Some("indexing"), Some(empty_progress)),
        (
            large_display.as_str(),
            None,
            Some(tau_proto::ProgressUpdate {
                current: Some(2),
                total: Some(3),
            }),
        ),
        ("display only after", None, None),
    ] {
        h.handle_extension_event_inner(
            &owner,
            Event::ToolProgressReported(tau_proto::ToolProgress {
                call_id: call_id.clone(),
                tool_name: ToolName::new("structured"),
                message: message.map(str::to_owned),
                progress,
                display: Some(tau_proto::ToolUseState {
                    args: label.to_owned(),
                    status: tau_proto::ToolUseStatus::InProgress,
                    ..Default::default()
                }),
            }),
        )
        .expect("report progress");
    }
    h.handle_extension_event_inner(
        &owner,
        Event::ToolResultReported(final_tool_result(
            call_id.as_str(),
            "structured",
            "finished",
        )),
    )
    .expect("report result");
    assert_snippet_result(&mut h, "read progress and terminal");
    let displays = event_log_events(&h)
        .into_iter()
        .filter_map(|event| match event {
            Event::ToolProgress(progress) if progress.call_id == call_id => {
                progress.display.map(|display| display.args)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        displays,
        [
            "display only before",
            "with message",
            large_display.as_str(),
            "display only after"
        ]
    );
    h.shutdown().expect("shutdown");
}

#[test]
fn nested_calls_route_to_owner_and_project_only_explicitly_selected_machine_data() {
    let td = TempDir::new().expect("test directory");
    let (mut h, prompt) = setup(td.path(), true);
    batch(
        &mut h,
        &prompt,
        &[(
            "outer",
            "main",
            "tool=tools.structured\na=tools.structured()\nb=tool()\nprint((await b)['answer'], end='')",
        )],
    );
    for _ in 0..4 {
        callback(&mut h);
    }
    let calls = event_log_events(&h)
        .into_iter()
        .filter_map(|e| match e {
            Event::ToolStarted(s) if s.tool_name.as_str() == "structured" => {
                assert_eq!(
                    s.parent_call_id.as_ref().map(ToolCallId::as_str),
                    Some("outer")
                );
                Some(s.call_id)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(calls.len(), 2);
    for (id, answer) in calls.iter().zip(["unselected secret", "chosen value"]) {
        let mut result = final_tool_result(id.as_str(), "structured", "");
        result.result = tau_proto::ToolOutput::new()
            .body("inner native text")
            .data(tau_proto::json_to_cbor(
                &serde_json::json!({"answer":answer}),
            ))
            .into_cbor()
            .expect("valid tool result");
        h.handle_extension_event_inner(
            &crate::test_connection_id("nested-owner"),
            Event::ToolResultReported(result),
        )
        .expect("dispatch fixture");
    }
    drive(&mut h, 1);
    let history = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(prompt.agent_id.as_str())
        .expect("agent history");
    let text = serde_json::to_string(&history).expect("serialize history");
    assert!(text.contains("chosen value"), "{text}");
    assert!(!text.contains("unselected secret"));
    assert!(!text.contains("inner native text"));
    for id in &calls {
        assert!(!text.contains(id.as_str()));
    }
    let assert_restore = |h: &Harness| {
        let events = h
            .session_runtime
            .store
            .session_restore_events(h.session_runtime.current_session_id.as_str())
            .expect("session restore stream");
        for record in events {
            let event = serde_json::to_string(&record.event).expect("restore event");
            for id in &calls {
                assert!(
                    !event.contains(id.as_str()),
                    "inner call in restore history: {event}"
                );
            }
        }
    };
    assert_restore(&h);
    h.shutdown().expect("shutdown");
    drop(h);
    let mut resumed =
        quiet_provider_harness_with_start_reason(td.path(), tau_proto::SessionStartReason::Resume)
            .expect("cold resume");
    assert_restore(&resumed);
    resumed.shutdown().expect("shutdown");
}

fn session_debug(td: &TempDir) -> String {
    std::fs::read_to_string(
        tau_config::settings::sessions_dir_of(td.path()).join("s1/events.jsonl"),
    )
    .expect("session debug log")
}

#[test]
fn nested_reports_stay_live_but_out_of_session_debug_jsonl() {
    let td = TempDir::new().expect("test directory");
    let (mut h, prompt) = setup(td.path(), true);
    batch(
        &mut h,
        &prompt,
        &[(
            "outer",
            "main",
            "print(len(await tools.structured()), end='')",
        )],
    );
    callback(&mut h);
    callback(&mut h);
    let [id]: [ToolCallId; 1] = nested_calls(&h, "outer", "structured")
        .try_into()
        .expect("child");
    let owner = crate::test_connection_id("nested-owner");
    connect_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::TOOL_RESULT_REPORTED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept reports");
    let report = |call: &str, text: &str| {
        Event::ToolResultReported(final_tool_result(call, "structured", text))
    };
    let reply = |event| InterceptReply {
        action: InterceptAction::Pass(Some(Box::new(event))),
    };
    let log_reply = |h: &mut Harness, reply| {
        h.log_event(&HarnessEvent::from_connection_for_test(
            crate::test_connection_id("interceptor"),
            tau_proto::HarnessInputMessage::InterceptReply(reply),
        ));
    };
    for marker in ["child-dropped", "child-original"] {
        h.handle_extension_event_inner(&owner, report(id.as_str(), marker))
            .expect("park report");
        assert!(h.runtime_io.publication.pending_intercept.is_some());
        let response = if marker == "child-dropped" {
            InterceptReply {
                action: InterceptAction::Drop,
            }
        } else {
            // Short strings evade per-string debug compaction.
            let mut result = final_tool_result(id.as_str(), "structured", "");
            result.display = Some(tau_proto::ToolUseState {
                args: "child-display".into(),
                ..Default::default()
            });
            result.result =
                tau_proto::json_to_cbor(&serde_json::json!(vec!["child-replacement"; 16384]));
            reply(Event::ToolResultReported(result))
        };
        log_reply(&mut h, response.clone());
        h.handle_extension_event(
            "interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(response)),
        )
        .expect("resolve parked report");
    }
    assert_snippet_result(&mut h, "16384");
    assert!(h.runtime_io.publication.pending_intercept.is_none());
    log_reply(&mut h, reply(report(id.as_str(), "child-unmatched")));
    log_reply(&mut h, reply(report("outer", "direct-unmatched")));
    let debug = session_debug(&td);
    assert!(debug.contains("direct-unmatched"));
    assert!(debug.contains("16384"));
    assert!(!debug.contains("child-"));
    h.shutdown().expect("shutdown");
}

#[test]
fn unloading_vm_keeps_started_extension_charged_until_its_late_result() {
    let td = TempDir::new().expect("test directory");
    let (mut h, prompt) = setup(td.path(), true);
    batch(
        &mut h,
        &prompt,
        &[("outer", "main", "import_tool('functions','structured')()")],
    );
    drive(&mut h, 1);
    let id = h
        .tool_routing
        .tool_runtime
        .exec_inner_calls
        .keys()
        .next()
        .expect("started nested call")
        .clone();
    h.remove_agent_after_prompt_closure(&prompt.agent_id);
    assert!(h.runtime_io.codemode.is_empty());
    assert!(
        h.tool_routing
            .tool_runtime
            .exec_inner_calls
            .contains_key(&id)
    );
    let result = final_tool_result(id.as_str(), "structured", "child-after-unload");
    h.handle_extension_event_inner(
        &crate::test_connection_id("nested-owner"),
        Event::ToolResultReported(result),
    )
    .expect("settle orphaned nested call");
    h.handle_extension_event_inner(
        &crate::test_connection_id("nested-owner"),
        Event::ToolResultReported(final_tool_result(
            id.as_str(),
            "structured",
            "child-duplicate",
        )),
    )
    .expect("late duplicate");
    let debug = session_debug(&td);
    assert!(!debug.contains("child-after-unload") && !debug.contains("child-duplicate"));
    assert!(
        !h.tool_routing
            .tool_runtime
            .exec_inner_calls
            .contains_key(&id)
    );
    assert!(
        !h.tool_routing
            .tool_runtime
            .pending_tool_providers
            .contains_key(&id)
    );
    h.shutdown().expect("shutdown");
}

#[test]
fn nested_tool_syntax_rejects_disabled_and_recursive_tools_without_starting_them() {
    let td = TempDir::new().expect("test directory");
    let (mut h, prompt) = setup(td.path(), true);
    batch(
        &mut h,
        &prompt,
        &[
            ("denied", "main", "import_tool('functions','hidden')"),
            ("recursion", "main", "import_tool('functions','exec')"),
            ("direct", "main", "tools.hidden()"),
            ("alias", "main", "alias = tools.hidden"),
            ("opt-out", "main", "tools.direct()"),
            ("direct-recursion", "main", "tools.exec(code='pass')"),
        ],
    );
    drive(&mut h, 6);
    for (id, reason) in [
        ("denied", "tool not enabled for this snippet"),
        ("recursion", "tool unavailable inside exec"),
        ("direct", "tool not enabled for this snippet"),
        ("alias", "tool not enabled for this snippet"),
        ("opt-out", "tool unavailable inside exec"),
        ("direct-recursion", "tool unavailable inside exec"),
    ] {
        assert!(
            event_log_contains_any_source(
                &h,
                |e| matches!(e, Event::ProviderToolError(r) if r.call_id.as_str() == id && r.message.contains(reason))
            ),
            "{id} should fail with {reason}"
        );
    }
    assert!(!event_log_contains_any_source(
        &h,
        |e| matches!(e,Event::ToolStarted(r) if r.call_id.as_str().starts_with("exec-"))
    ));
    h.shutdown().expect("shutdown");
}

#[test]
fn bound_alias_rechecks_current_role_before_starting_tool() {
    let td = TempDir::new().expect("test directory");
    let (mut h, prompt) = setup(td.path(), true);
    batch(
        &mut h,
        &prompt,
        &[
            ("bind", "main", "alias = tools.unsigned"),
            ("invoke", "main", "alias()"),
        ],
    );
    drive(&mut h, 1);
    assert!(event_log_contains_any_source(
        &h,
        |e| matches!(e, Event::ProviderToolResult(r) if r.call_id.as_str() == "bind")
    ));

    let role = h.role_name_for_agent_id(&prompt.agent_id);
    h.config
        .available_roles
        .get_mut(&role)
        .expect("active role")
        .disable_tools
        .push(ToolName::new("unsigned"));
    drive(&mut h, 1);
    assert!(event_log_contains_any_source(
        &h,
        |e| matches!(e, Event::ProviderToolError(r) if r.call_id.as_str() == "invoke" && r.message.contains("current role does not enable this tool"))
    ));
    assert!(!event_log_contains_any_source(
        &h,
        |e| matches!(e, Event::ToolStarted(r) if r.call_id.as_str().starts_with("exec-"))
    ));
    h.shutdown().expect("shutdown");
}

#[test]
fn cached_bare_shell_rechecks_current_role_for_calls_and_new_bindings() {
    let state = TempDir::new().expect("test state");
    let mut h = real_shell_harness(state.path(), Codemode::ExecOnly);
    let prompt = start_exec_prompt(&mut h, true);
    batch(
        &mut h,
        &prompt,
        &[
            ("bind", "main", "run = bash"),
            ("invoke", "main", "run(command='echo denied')"),
            ("rebind", "main", "import_tool('functions', 'bash')"),
        ],
    );
    drive(&mut h, 1);
    assert!(event_log_contains_any_source(
        &h,
        |e| matches!(e, Event::ProviderToolResult(r) if r.call_id.as_str() == "bind")
    ));

    let role = h.role_name_for_agent_id(&prompt.agent_id);
    let policy = h
        .config
        .available_roles
        .get_mut(&role)
        .expect("active role");
    policy.enable_tools.retain(|tool| tool.as_str() != "bash");
    policy.disable_tools.push(ToolName::new("bash"));
    drive(&mut h, 2);
    for id in ["invoke", "rebind"] {
        assert!(
            event_log_contains_any_source(&h, |e| matches!(
                e,
                Event::ProviderToolError(r) if r.call_id.as_str() == id
                    && r.message.contains("current role does not enable this tool")
            )),
            "{id}"
        );
    }
    assert!(!event_log_contains_any_source(
        &h,
        |e| matches!(e, Event::ToolStarted(r) if r.parent_call_id.is_some())
    ));
    h.shutdown().expect("shutdown");
}

#[test]
fn intercepted_exec_admission_respects_cancellation_commit_order() {
    use tau_proto::EventName;
    for cancel_first in [true, false] {
        let td = TempDir::new().expect("directory");
        let (mut h, prompt) = setup(td.path(), true);
        batch(
            &mut h,
            &prompt,
            &[
                (
                    "active",
                    "main",
                    r#"tool=import_tool('functions','structured')
interrupted=False
try:
    child=tool()
except KeyboardInterrupt:
    interrupted=True"#,
                ),
                (
                    "outer",
                    "main",
                    if cancel_first {
                        "print((interrupted, len(pending_calls())), end='')"
                    } else {
                        "print(await child, end='')"
                    },
                ),
            ],
        );
        callback(&mut h); // Import; the next worker callback requests the child.
        connect_test_tool(&mut h, "interceptor");
        let first = if cancel_first {
            EventName::TOOL_CANCEL_REQUEST
        } else {
            EventName::TOOL_REQUEST
        };
        h.handle_extension_event(
            "interceptor",
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(first)],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("intercept first publication");
        if cancel_first {
            h.publish_scheduled_tool_cancel_request("active".into());
            callback(&mut h);
        } else {
            callback(&mut h);
            h.publish_scheduled_tool_cancel_request("active".into());
        }
        let publication = &h.runtime_io.publication;
        let held = &publication.pending_intercept.as_ref().expect("held").event;
        let deferred = publication.deferred.front().expect("deferred").event();
        let (cancel, request) = if cancel_first {
            (held, deferred)
        } else {
            (deferred, held)
        };
        assert!(
            matches!(cancel, Event::ToolCancelRequest(c) if c.target_call_id.as_str()=="active")
        );
        assert!(matches!(request, Event::ToolRequest(r) if r.tool_name.as_str()=="structured"));
        h.handle_extension_event(
            "interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(None),
            })),
        )
        .expect("release first publication");
        drive(&mut h, 1);
        assert!(event_log_contains_any_source(
            &h,
            |e| matches!(e,Event::ToolCancelled(r) if r.call_id.as_str()=="active")
        ));
        let children = nested_calls(&h, "active", "structured");
        assert_eq!(children.len(), usize::from(!cancel_first));
        assert_eq!(
            h.tool_routing.tool_runtime.exec_inner_calls.len(),
            children.len()
        );
        if cancel_first {
            assert_snippet_result(&mut h, "(True, 0)");
        } else {
            // The interceptor reply starts the admitted child synchronously
            // before draining the deferred cancellation.
            let events = event_log_events(&h);
            let start = events
                .iter()
                .position(|e| matches!(e, Event::ToolStarted(s) if s.call_id == children[0]))
                .expect("child started");
            let cancel = events.iter().position(|e| matches!(e, Event::ToolCancelRequest(c) if c.target_call_id.as_str()=="active")).expect("cancel committed");
            assert!(start < cancel);
            h.handle_extension_event_inner(
                &crate::test_connection_id("nested-owner"),
                Event::ToolResultReported(final_tool_result(
                    children[0].as_str(),
                    "structured",
                    "survived",
                )),
            )
            .expect("finish admitted child");
            assert_snippet_result(&mut h, "survived");
        }
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn cancel_queued_and_awaiting_calls_preserves_python_cleanup_and_outstanding_tool() {
    let td = TempDir::new().expect("test directory");
    let (mut h, prompt) = setup(td.path(), true);
    batch(
        &mut h,
        &prompt,
        &[
            (
                "active",
                "main",
                "tool=import_tool('functions','structured')\na=tool()\nmarker=0\ntry:\n await a\nfinally:\n assert pending_calls()[0] is a\n try:\n  tool()\n except KeyboardInterrupt:\n  cleanup_interrupted=True\n print('cleanup' * 2400)\n marker=41",
            ),
            ("queued", "main", "marker=0"),
            (
                "successor",
                "main",
                "assert cleanup_interrupted\nassert _tau_last_print == \'cleanup' * 2400 + '\\n'\nprint(marker + 1, end='')",
            ),
        ],
    );
    for _ in 0..3 {
        callback(&mut h);
    }
    let cid = ensure_test_user_agent(&mut h);
    for id in ["queued", "active"] {
        h.publish_tool_cancel_request_for(&cid, None, id.into())
            .expect("dispatch fixture");
        h.process_tool_cancellation_deadlines(Instant::now());
    }
    drive(&mut h, 2);
    for id in ["queued", "active"] {
        assert!(event_log_contains_any_source(
            &h,
            |e| matches!(e,Event::ToolCancelled(r) if r.call_id.as_str()==id)
        ));
    }
    assert!(event_log_contains_any_source(&h, |e| matches!(e,
        Event::ToolCancelled(r) if r.call_id.as_str()=="active" &&
            r.output.as_ref().is_some_and(|output| output.strip_suffix("\n\ncall-trace:\n1 structured pending").is_some_and(|printed| printed.len() == 16 * 1024) &&
                output.starts_with("Print truncated (16801 bytes): complete output in _tau_last_print"))
    )));
    assert!(event_log_contains_any_source(
        &h,
        |e| matches!(e,Event::ProviderToolResult(r) if r.call_id.as_str()=="successor" && r.result==CborValue::Text("42".into()))
    ));
    assert_eq!(h.tool_routing.tool_runtime.exec_inner_calls.len(), 1);
    let continuation = read_nth_prompt_created(&h, 1);
    batch(
        &mut h,
        &continuation,
        &[("outer", "main", "print(await a, end='')")],
    );
    callback(&mut h);
    let [child]: [ToolCallId; 1] = nested_calls(&h, "active", "structured")
        .try_into()
        .expect("one surviving child");
    h.handle_extension_event_inner(
        &crate::test_connection_id("nested-owner"),
        Event::ToolResultReported(final_tool_result(
            child.as_str(),
            "structured",
            "finished after cancellation",
        )),
    )
    .expect("finish child after next snippet starts waiting");
    assert_snippet_result(&mut h, "finished after cancellation");
    h.shutdown().expect("shutdown");
}

#[test]
fn exec_vm_limit_and_teardown_follow_the_agent_lifetime() {
    let td = TempDir::new().expect("test directory");
    let (mut h, prompt) = setup(td.path(), true);
    let agent = ensure_test_user_agent(&mut h);
    // Model the other supervisors without starting 128 child processes.
    let _slots: Vec<_> = (0..126)
        .map(|_| {
            h.runtime_io
                .codemode
                .acquire_slots(&agent)
                .expect("VM slot")
        })
        .collect();
    batch(
        &mut h,
        &prompt,
        &[
            ("first", "a", "x=7"),
            ("last", "b", "1"),
            ("limit", "c", "1"),
        ],
    );
    drive(&mut h, 2);
    assert!(event_log_contains_any_source(
        &h,
        |e| matches!(e, Event::ProviderToolResult(r) if r.call_id.as_str() == "last")
    ));
    assert!(event_log_contains_any_source(&h, |e| matches!(e,
        Event::ProviderToolError(r) if r.call_id.as_str() == "limit"
            && r.message == "exec VM limit reached (128 per agent); reuse an existing vm_id"
    )));
    let continuation = read_nth_prompt_created(&h, 1);
    batch(&mut h, &continuation, &[("reuse", "a", "print(x, end='')")]);
    drive(&mut h, 1);
    assert!(event_log_contains_any_source(
        &h,
        |e| matches!(e, Event::ProviderToolResult(r) if r.call_id.as_str() == "reuse" && r.result == CborValue::Text("7".into()))
    ));
    h.shutdown().expect("shutdown");
    drop(h);
    let mut restored =
        quiet_provider_harness_with_start_reason(td.path(), tau_proto::SessionStartReason::Resume)
            .expect("dispatch fixture");
    assert!(restored.runtime_io.codemode.is_empty());
    assert!(!event_log_contains_any_source(
        &restored,
        |e| matches!(e,Event::ToolStarted(r) if r.tool_name.as_str()=="exec")
    ));
    restored.shutdown().expect("shutdown");
}

fn record_worker_pid(h: &mut Harness, td: &TempDir) -> std::path::PathBuf {
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;
    let path = td.path().join("launch-worker");
    let pidfile = td.path().join("pid");
    let mut real = h
        .runtime_io
        .codemode
        .workers
        .remove(&Interpreter::Python)
        .expect("worker");
    std::fs::write(
        &path,
        format!(
            "#!/bin/sh\necho $$ > '{}'\nexec '{}' \"$@\"\n",
            pidfile.display(),
            real.executable.display()
        ),
    )
    .expect("launcher");
    std::fs::set_permissions(&path, Permissions::from_mode(0o700)).expect("executable");
    real.executable = path;
    h.runtime_io
        .codemode
        .workers
        .insert(Interpreter::Python, real);
    pidfile
}

fn kill_worker(pidfile: std::path::PathBuf) {
    let pid = std::fs::read_to_string(pidfile)
        .expect("child pid")
        .trim()
        .parse::<libc::pid_t>()
        .expect("pid");
    assert!(
        std::process::Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .status()
            .expect("terminate test worker")
            .success()
    );
}

#[test]
fn worker_exit_while_idle_releases_vm_without_another_feed() {
    let td = TempDir::new().expect("test directory");
    let (mut h, prompt) = setup(td.path(), true);
    let pidfile = record_worker_pid(&mut h, &td);
    batch(&mut h, &prompt, &[("outer", "main", "42")]);
    drive(&mut h, 1);
    kill_worker(pidfile);
    drive(&mut h, 1);
    assert!(h.runtime_io.codemode.is_empty());
    h.shutdown().expect("shutdown");
}

#[test]
fn queued_handoff_after_idle_worker_loss_settles_original_calls() {
    use crate::event::HarnessCommand;
    let td = TempDir::new().expect("test directory");
    let (mut h, prompt) = setup(td.path(), true);
    let pidfile = record_worker_pid(&mut h, &td);
    batch(
        &mut h,
        &prompt,
        &[("first", "main", "1"), ("second", "main", "2")],
    );
    let next_completion = || loop {
        if let HarnessEvent::Command(cmd @ HarnessCommand::ExecCompleted(_)) = h
            .runtime_io
            .rx
            .recv_timeout(Duration::from_secs(5))
            .expect("worker completion")
        {
            break cmd;
        }
    };
    let success = next_completion();
    kill_worker(pidfile);
    let retirement = next_completion();
    h.handle_harness_command(success)
        .expect("handoff to exiting supervisor");
    h.handle_harness_command(retirement)
        .expect("worker retirement");
    assert!(event_log_contains_any_source(
        &h,
        |e| matches!(e,Event::ProviderToolResult(r) if r.call_id.as_str()=="first")
    ));
    assert!(event_log_contains_any_source(
        &h,
        |e| matches!(e,Event::ProviderToolError(r) if r.call_id.as_str()=="second")
    ));
    assert!(h.runtime_io.codemode.is_empty());
    h.shutdown().expect("shutdown");
}

#[test]
fn retiring_agent_cannot_reuse_slots_held_by_supervisors() {
    use crate::codemode::Runtime;
    let mut runtime = Runtime::default();
    let agent = AgentId::parse("retiring").expect("valid slot fixture");
    let other = AgentId::parse("new").expect("valid slot fixture");
    let slots: Vec<_> = (0..128)
        .map(|_| runtime.acquire_slots(&agent).expect("valid slot fixture"))
        .collect();
    runtime.retire_agent(&agent);
    let agent_limit = "exec VM limit reached (128 per agent); reuse an existing vm_id";
    assert_eq!(
        runtime
            .acquire_slots(&agent)
            .expect_err("agent at capacity"),
        agent_limit
    );
    let extra: Vec<_> = (128..512)
        .map(|i| {
            runtime
                .acquire_slots(
                    &AgentId::parse(format!("other-{}", i / 128)).expect("valid slot fixture"),
                )
                .expect("valid slot fixture")
        })
        .collect();
    runtime.clear();
    assert_eq!(
        runtime
            .acquire_slots(&agent)
            .expect_err("both caps reached"),
        agent_limit
    );
    assert_eq!(
        runtime
            .acquire_slots(&other)
            .expect_err("session at capacity"),
        "exec VM limit reached (512 per session); reuse an existing VM or ask the operator to unload an idle VM owner"
    );
    drop(slots);
    assert!(runtime.acquire_slots(&agent).is_ok());
    drop(extra);
}

#[test]
fn exclusive_exec_retries_default_vm_after_session_saturation() {
    let td = TempDir::new().expect("test directory");
    let mut h = real_shell_harness(td.path(), Codemode::ExecOnly);
    let prompt = start_exec_prompt(&mut h, true);
    assert_exclusive_tools(&prompt, ["exec", "wait"]);
    let mut slots: Vec<_> = (0..512)
        .map(|i| {
            h.runtime_io
                .codemode
                .acquire_slots(
                    &AgentId::parse(format!("slot-owner-{}", i / 128)).expect("slot owner"),
                )
                .expect("session slot")
        })
        .collect();
    h.handle_provider_response_finished(provider_tool_response(
        &prompt,
        "first",
        "exec",
        tau_proto::json_to_cbor(&serde_json::json!({"code": "state = 0"})),
    ))
    .expect("dispatch first call");
    assert!(h.runtime_io.codemode.is_empty());
    assert_eq!(
        event_log_count(&h, |e| matches!(e,
            Event::ProviderToolError(r) if r.call_id.as_str() == "first"
                && r.message == "exec VM limit reached (512 per session); reuse an existing VM or ask the operator to unload an idle VM owner"
        )),
        1
    );

    drop(slots.pop().expect("one freed slot"));
    let continuation = read_nth_prompt_created(&h, 1);
    h.handle_provider_response_finished(provider_tool_response(
        &continuation,
        "retry",
        "exec",
        tau_proto::json_to_cbor(&serde_json::json!({"code": "state = 42"})),
    ))
    .expect("retry first call");
    drive(&mut h, 1);
    assert!(event_log_contains_any_source(&h, |e| matches!(e,
        Event::ProviderToolResult(r) if r.call_id.as_str() == "retry"
    )));
    // The session is full again, but reusing the VM preserves its globals.
    let continuation = read_nth_prompt_created(&h, 2);
    assert_snippet(&mut h, &continuation, "print(state, end='')", "42");
    h.shutdown().expect("shutdown");
}

#[test]
fn worker_exit_during_await_retires_vm_and_fails_queued_call_without_replay() {
    let td = TempDir::new().expect("test directory");
    let (mut h, prompt) = setup(td.path(), true);
    let pidfile = record_worker_pid(&mut h, &td);
    batch(
        &mut h,
        &prompt,
        &[
            (
                "active",
                "main",
                "h=import_tool('functions','structured')()\nawait h",
            ),
            ("queued", "main", "1"),
        ],
    );
    for _ in 0..3 {
        callback(&mut h);
    }
    kill_worker(pidfile);
    drive(&mut h, 1);
    assert!(h.runtime_io.codemode.is_empty());
    for id in ["active", "queued"] {
        assert!(event_log_contains_any_source(
            &h,
            |e| matches!(e,Event::ProviderToolError(r) if r.call_id.as_str()==id)
        ));
    }
    h.shutdown().expect("shutdown");
}

#[test]
fn exec_quiet_wait_keeps_native_result_unless_input_or_fallback_seals_the_round() {
    enum Cut {
        Quiet,
        Interrupt,
        Expire,
    }
    for (seconds, raw, scenario) in [
        (None, false, Cut::Expire),
        (Some(120), false, Cut::Quiet),
        (Some(120), false, Cut::Interrupt),
        (Some(120), false, Cut::Expire),
        (Some(1), false, Cut::Expire),
        (Some(2), false, Cut::Expire),
        (Some(1), true, Cut::Expire),
        (Some(2), true, Cut::Expire),
        (Some(1440), false, Cut::Expire),
    ] {
        let td = TempDir::new().expect("directory");
        let (mut h, prompt) = if raw {
            let mut h = quiet_provider_harness(td.path()).expect("harness");
            enable_worker(&mut h, Codemode::ExecOnly);
            for model in h.provider_runtime.model_info.values_mut() {
                model.supported_tool_types.push(tau_proto::ToolType::Custom);
            }
            let prompt = start_exec_prompt(&mut h, true);
            (h, prompt)
        } else {
            setup(td.path(), true)
        };
        let cid = ensure_test_user_agent(&mut h);
        let arguments = if raw {
            let seconds = seconds.expect("raw monitored wait");
            CborValue::Text(format!(
                "# tau: {{\"monitor\":true,\"wait_seconds\":{seconds}}}\nprint(42, end='')"
            ))
        } else {
            let mut args = serde_json::json!({"code":"print(42, end='')"});
            if let Some(seconds) = seconds {
                args["wait_seconds"] = seconds.into();
            }
            tau_proto::json_to_cbor(&args)
        };
        let mut response = provider_tool_response(&prompt, "outer", "exec", arguments);
        if raw {
            let ContextItem::ToolCall(call) = &mut response.output_items[0] else {
                unreachable!()
            };
            call.tool_type = tau_proto::ToolType::Custom;
        }
        let before = Instant::now();
        h.handle_provider_response_finished(response)
            .expect("dispatch");
        // Hold worker ingress until after the simulated clock cut.
        let round = h.provisional_tool_round(&cid).expect("provisional");
        let after = Instant::now();
        if seconds.is_some() {
            assert!(h.next_tool_runtime_reminder_deadline().is_none());
        }
        let start = round.eligible_at - Duration::from_secs(2);
        assert!(before <= start && start <= after);
        assert_eq!(
            round.fallback_at,
            start + Duration::from_secs(seconds.unwrap_or(15).max(2))
        );
        let cut = if matches!(scenario, Cut::Expire) {
            round.fallback_at - Duration::from_nanos(1)
        } else {
            start + Duration::from_secs(16)
        };
        h.process_runtime_deadlines_at(cut);
        assert_eq!(
            event_log_count(&h, |e| matches!(e, Event::ProviderToolResult(_))),
            0
        );
        match scenario {
            Cut::Interrupt => {
                let target = durable_agent_id_for_conversation(&h, &cid);
                h.publish_agent_delivery_with_advice(
                    &cid,
                    target.to_string(),
                    "new input".into(),
                    tau_proto::AgentMessageKind::Message,
                    Some(Duration::ZERO),
                )
                .expect("input");
                h.process_background_deadlines_at(start + Duration::from_secs(17));
            }
            Cut::Expire => {
                h.process_background_deadlines_at(round.fallback_at);
            }
            Cut::Quiet => {
                assert_snippet_result(&mut h, "42");
                h.shutdown().expect("shutdown");
                continue;
            }
        }
        let reminder = h.next_tool_runtime_reminder_deadline().expect("armed");
        let threshold = Duration::from_secs(60);
        assert!(before + threshold <= reminder && reminder <= after + threshold);
        drive(&mut h, 1);
        h.process_background_deadlines_at(round.fallback_at);
        assert_eq!(
            event_log_count(&h, |e| matches!(e, Event::ProviderToolResult(r)
            if r.call_id.as_str()=="outer" && r.kind==tau_proto::ToolResultKind::BackgroundPlaceholder)),
            1
        );
        assert_eq!(
            event_log_count(&h, |e| {
                let Event::ToolBackgroundResult(result) = e else {
                    return false;
                };
                result.call_id.as_str() == "outer"
                    && if raw {
                        result
                            .captured_output
                            .as_ref()
                            .is_some_and(|output| output.text.contains("42"))
                    } else {
                        result.result.as_text() == Some("42")
                    }
            }),
            1,
            "missing successful completion for wait_seconds={seconds:?}, raw={raw}"
        );
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn exec_quiet_wait_applies_before_intercepted_start_commits() {
    let td = TempDir::new().expect("directory");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    enable_worker(&mut h, Codemode::ExecOnly);
    for model in h.provider_runtime.model_info.values_mut() {
        model.supported_tool_types.push(tau_proto::ToolType::Custom);
    }
    let prompt = start_exec_prompt(&mut h, true);
    connect_test_tool(&mut h, "start-interceptor");
    h.handle_extension_event(
        "start-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(tau_proto::EventName::TOOL_STARTED)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept starts");
    let mut response = provider_tool_response(
        &prompt,
        "outer",
        "exec",
        CborValue::Text("# tau: {\"wait_seconds\":120}\nprint(42, end='')".into()),
    );
    let ContextItem::ToolCall(call) = &mut response.output_items[0] else {
        unreachable!()
    };
    call.tool_type = tau_proto::ToolType::Custom;
    h.handle_provider_response_finished(response)
        .expect("dispatch");
    assert!(h.runtime_io.publication.pending_intercept.is_some());
    h.process_background_deadlines_at(Instant::now() + Duration::from_secs(16));
    h.handle_extension_event(
        "start-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release start");
    assert_snippet_result(&mut h, "42");
    h.shutdown().expect("shutdown");
}

#[test]
fn exec_background_placeholder_snapshots_the_current_vm_queue() {
    for advance in [false, true] {
        let td = TempDir::new().expect("directory");
        let (mut h, prompt) = setup(td.path(), true);
        let vm = if advance {
            "other\nstatus: forged"
        } else {
            "main"
        };
        let calls = [
            ("a", vm, "1"),
            ("b", vm, "2"),
            ("c", vm, "3"),
            ("d", "independent", "4"),
        ];
        let snippets = calls.map(|(_, _, value)| format!("print({value}, end='')"));
        let snippets = std::array::from_fn::<_, 4, _>(|i| {
            let (id, vm, _) = calls[i];
            (id, vm, snippets[i].as_str())
        });
        // Hold worker ingress during handoff. In the second case let A finish
        // first, so B is active and C is now waiting on B instead of A.
        let (pending, owner, rendered_vm) = if advance {
            batch(&mut h, &prompt, &snippets[..3]);
            drive(&mut h, 1);
            (&calls[1..3], "b", r"other\nstatus: forged")
        } else {
            batch(&mut h, &prompt, &snippets);
            (&calls[..], "a", "main")
        };
        let deadline = h.next_provisional_background_deadline().expect("fallback");
        h.process_background_deadlines_at(deadline);
        drive(&mut h, pending.len());
        let events = event_log_events(&h);
        for &(id, name, value) in pending {
            let expected = if name == vm && id != owner {
                format!(
                    "status: queued-in-background\ntool_call_id: {id}\nvm_id: {rendered_vm}\nactive_tool_call_id: {owner}"
                )
            } else {
                format!("status: running-in-background\ntool_call_id: {id}")
            };
            let placeholders: Vec<_> = events
                .iter()
                .filter_map(|e| match e {
                    Event::ProviderToolResult(r)
                        if r.call_id.as_str() == id
                            && r.kind == tau_proto::ToolResultKind::BackgroundPlaceholder =>
                    {
                        Some(tau_proto::ToolResponse::from_cbor(&r.result).render())
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(placeholders, [expected]);
            let terminals: Vec<_> = events
                .iter()
                .filter_map(|e| match e {
                    Event::ToolBackgroundResult(r) if r.call_id.as_str() == id => {
                        Some(r.result.as_text())
                    }
                    Event::ToolBackgroundError(r) if r.call_id.as_str() == id => {
                        panic!("unexpected error for {id}")
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(terminals, [Some(value)]);
        }
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn default_sibling_can_background_an_extended_exec_wait() {
    let td = TempDir::new().expect("directory");
    let (mut h, prompt) = setup(td.path(), true);
    let mut response = provider_tool_response(
        &prompt,
        "extended",
        "exec",
        tau_proto::json_to_cbor(&serde_json::json!({"code":"42","wait_seconds":120})),
    );
    response.output_items.extend(
        provider_tool_response(
            &prompt,
            "default",
            "exec",
            tau_proto::json_to_cbor(&serde_json::json!({"code":"43"})),
        )
        .output_items,
    );
    let before = Instant::now();
    h.handle_provider_response_finished(response)
        .expect("dispatch");
    let deadline = h.next_provisional_background_deadline().expect("fallback");
    let delay = Duration::from_secs(15);
    assert!(before + delay <= deadline && deadline <= Instant::now() + delay);
    let placeholders = |h: &Harness| {
        event_log_count(h, |e| {
            matches!(e, Event::ProviderToolResult(r)
        if r.kind == tau_proto::ToolResultKind::BackgroundPlaceholder)
        })
    };
    h.process_background_deadlines_at(deadline - Duration::from_nanos(1));
    assert_eq!(placeholders(&h), 0);
    h.process_background_deadlines_at(deadline);
    assert_eq!(placeholders(&h), 2);
    drive(&mut h, 2);
    h.shutdown().expect("shutdown");
}

#[test]
fn invalid_exec_wait_rejects_the_snippet_before_dispatch_to_python() {
    for value in [
        serde_json::json!(0),
        serde_json::json!(-1),
        serde_json::json!(1441),
        serde_json::json!(2.5),
        serde_json::json!(false),
    ] {
        let td = TempDir::new().expect("directory");
        let (mut h, prompt) = setup(td.path(), true);
        h.handle_provider_response_finished(provider_tool_response(
            &prompt,
            "outer",
            "exec",
            tau_proto::json_to_cbor(&serde_json::json!({"code":"42","wait_seconds":value})),
        ))
        .expect("dispatch");
        assert!(
            event_log_contains_any_source(&h, |e| matches!(e,
            Event::ProviderToolError(r) if r.call_id.as_str()=="outer")),
            "accepted {value}"
        );
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn background_exec_retains_nested_authority_and_returns_cancelled_cleanup_output() {
    let td = TempDir::new().expect("directory");
    let (mut h, prompt) = setup(td.path(), true);
    let code = "tool=import_tool('functions','structured')\nh=tool()\ntry:\n await h\nfinally:\n print('cleanup ran' * 1000)";
    h.handle_provider_response_finished(provider_tool_response(
        &prompt,
        "background",
        "exec",
        tau_proto::json_to_cbor(&serde_json::json!({"code": code, "wait_seconds":120})),
    ))
    .expect("dispatch");
    h.process_background_deadlines_at(Instant::now() + Duration::from_secs(120));
    assert!(event_log_contains_any_source(
        &h,
        |e| matches!(e,Event::ProviderToolResult(r) if r.call_id.as_str()=="background" && r.kind==tau_proto::ToolResultKind::BackgroundPlaceholder)
    ));
    for _ in 0..3 {
        callback(&mut h);
    }
    let cid = ensure_test_user_agent(&mut h);
    h.publish_tool_cancel_request_for(&cid, None, "background".into())
        .expect("cancel background");
    h.process_tool_cancellation_deadlines(Instant::now());
    drive(&mut h, 1);
    assert!(event_log_contains_any_source(
        &h,
        |e| matches!(e,Event::ToolBackgroundError(r) if r.call_id.as_str()=="background" &&
            r.outcome == tau_proto::ToolBackgroundErrorOutcome::Cancelled &&
            r.captured_output.as_ref().is_some_and(|o| o.text.starts_with("cleanup ran") &&
                o.text.len() <= 8 * 1024 && o.omitted_bytes > 0))
    ));
    let continuation = read_nth_prompt_created(&h, 1);
    batch(
        &mut h,
        &continuation,
        &[(
            "outer",
            "main",
            "try:\n _tau_last_print\nexcept NameError:\n pass\nelse:\n assert False\nprint('no overflow save', end='')",
        )],
    );
    assert_snippet_result(&mut h, "no overflow save");
    h.shutdown().expect("shutdown");
}

#[test]
fn intercepted_inner_start_fails_its_handle_and_releases_the_route() {
    let td = TempDir::new().expect("directory");
    let (mut h, prompt) = setup(td.path(), true);
    batch(
        &mut h,
        &prompt,
        &[(
            "outer",
            "main",
            "tool=import_tool('functions','structured')\nh=tool()\nprint((await h).message)",
        )],
    );
    callback(&mut h);
    connect_test_tool(&mut h, "start-interceptor");
    h.handle_extension_event(
        "start-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(tau_proto::EventName::TOOL_STARTED)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept starts");
    callback(&mut h);
    assert!(h.runtime_io.publication.pending_intercept.is_some());
    h.handle_extension_event(
        "start-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Drop,
        })),
    )
    .expect("reject start");
    drive(&mut h, 1);
    assert!(h.tool_routing.tool_runtime.exec_inner_calls.is_empty());
    assert!(!event_log_contains_any_source(
        &h,
        |e| matches!(e,Event::ToolStarted(s) if s.tool_name.as_str()=="structured")
    ));
    assert!(event_log_contains_any_source(
        &h,
        |e| matches!(e,Event::ProviderToolResult(r) if r.call_id.as_str()=="outer" && matches!(&r.result,CborValue::Text(text) if text.contains("start was rejected")))
    ));
    h.shutdown().expect("shutdown");
}

#[test]
fn nested_await_handles_escaped_error_details_and_recovers_from_dense_gather() {
    let td = TempDir::new().expect("test directory");
    let (mut h, prompt) = setup(td.path(), true);
    let code = r#"
import asyncio
failed = tools.structured()
dense = tools.structured()
sibling = tools.structured()
failure = await failed
assert len(failure.message) == 65534
assert len(failure.details) == 1048576 and failure.details[-1] == '\x01'
try:
    await asyncio.gather(dense, sibling)
except MemoryError:
    caught = True
assert caught
print('recovered', end='')
"#;
    batch(&mut h, &prompt, &[("launch", "main", code)]);
    for _ in 0..4 {
        callback(&mut h);
    }
    let [failed, dense, sibling]: [ToolCallId; 3] = nested_calls(&h, "launch", "structured")
        .try_into()
        .expect("three nested calls");
    let owner = crate::test_connection_id("nested-owner");
    let mut error = tool_error(failed.as_str(), "structured", &"e".repeat(65534));
    error.details = Some(CborValue::Text("\x01".repeat(1024 * 1024)));
    let mut values = final_tool_result(dense.as_str(), "structured", "");
    values.result = CborValue::Array(vec![0.into(); 70_000]);
    for event in [
        Event::ToolErrorReported(error),
        Event::ToolResultReported(values),
        Event::ToolResultReported(final_tool_result(
            sibling.as_str(),
            "structured",
            "still here",
        )),
    ] {
        h.handle_extension_event_inner(&owner, event)
            .expect("report terminal");
    }
    assert_eq!(
        snippet_result_for(&mut h, "launch").as_text(),
        Some("recovered")
    );
    let continuation = read_nth_prompt_created(&h, 1);
    assert_snippet(
        &mut h,
        &continuation,
        "print(await sibling, end='')",
        "still here",
    );
    h.shutdown().expect("shutdown");
}

fn lite_policy(external: bool) -> tau_config::WebToolsPolicy {
    serde_json::from_value(serde_json::json!({
        "allowed_domains":["example.org"],
        "search":{"candidates":{
            "native":{"kind":"model_provider","priority":10,"access":"live","context_size":"high"},
            "standalone":{"kind":"tool","tool":"codex_search_PROVIDER"},
            "external":{"enable":external,"kind":"tool","tool":"external_search","priority":20}
        }},
        "fetch":{"candidates":{"off":{"enable":false}}}
    }))
    .expect("policy")
}

fn lite_harness(dir: &std::path::Path) -> Harness {
    let mut h = quiet_provider_harness(dir).expect("harness");
    enable_worker(&mut h, Codemode::ExecOnly);
    connect_ready_configured_extension(&mut h, "web", "web", tau_proto::ClientKind::Tool);
    let model: tau_proto::ModelId = "test/model".into();
    let owner = h.provider_runtime.model_routes[&model].clone();
    let native = tau_proto::StandaloneSearch::tool_name(&model.provider);
    h.provider_runtime
        .model_info
        .get_mut(&model)
        .expect("model")
        .tags
        .push(tau_proto::ModelTag::new(
            tau_proto::StandaloneSearch::MODEL_TAG,
        ));
    let role = h
        .config
        .available_roles
        .get_mut(&h.config.selected_role)
        .expect("role");
    role.enable_tools.push(ToolName::new("web_search"));
    role.web_tools = lite_policy(true);
    let external = crate::test_connection_id("web");
    for (name, connection, scope) in [
        (native.as_str(), &owner, Some(model.provider.clone())),
        ("external_search", &external, None),
    ] {
        let mut tool = shared_test_tool_spec(name);
        tool.model_visible_name = Some(ToolName::new("web_search"));
        tool.tags.extend(
            [
                tau_proto::WEB_SEARCH_TOOL_TAG,
                tau_proto::WEB_PROVIDER_FILTER_DOMAIN_ENFORCEMENT_TAG,
            ]
            .map(tau_proto::ToolTag::new),
        );
        tool.provider_scope = scope;
        tool.parameters = Some(
            serde_json::json!({"type":"object","properties":{"query":{"type":"string"}},"required":["query"]}),
        );
        tool.exec_signature = Some("(*, query: str) -> str".into());
        h.tool_routing.registry.register(connection, tool);
    }
    h
}

/// A Lite tool and the external alias must both survive exec projection,
/// admission and the second live backing check after interception.
#[test]
fn nested_lite_search_freezes_native_and_explicit_external_routes() {
    let td = TempDir::new().expect("directory");
    let mut h = lite_harness(td.path());
    let model: tau_proto::ModelId = "test/model".into();
    let owner = h.provider_runtime.model_routes[&model].clone();
    let native = tau_proto::StandaloneSearch::tool_name(&model.provider);
    let external = crate::test_connection_id("web");
    let prompt = start_exec_prompt(&mut h, true);
    assert!(prompt.hosted_tools.is_empty());
    assert!(prompt.system_prompt.contains("More families:"));
    assert!(!prompt.system_prompt.contains("web_search(*, query: str)"));
    batch(
        &mut h,
        &prompt,
        &[(
            "outer",
            "main",
            r#"
a=tools.web_search(query="native query")
b=tools.web_search_external(query="external query")
assert "adapter: native" in (await a)
assert "adapter: tavily" in (await b)
print("both-routed", end='')
"#,
        )],
    );
    for _ in 0..3 {
        callback(&mut h);
    }
    for (name, connection, adapter) in [
        (native.as_str(), &owner, "native"),
        ("external_search", &external, "tavily"),
    ] {
        let started = event_log_events(&h)
            .into_iter()
            .find_map(|e| match e {
                Event::ToolStarted(call) if call.tool_name.as_str() == name => Some(call),
                _ => None,
            })
            .expect("started");
        let policy = started.invocation_policy;
        assert_eq!(
            policy.allowed_web_domains,
            Some(vec!["example.org".to_owned()])
        );
        if adapter == "native" {
            let binding = policy.standalone_search.expect("hidden binding");
            assert_eq!(binding.model, model);
            assert_eq!(binding.access, tau_proto::ProviderWebSearchAccess::Live);
            assert_eq!(
                binding.context_size,
                Some(tau_proto::WebSearchContextSize::High)
            );
        } else {
            assert!(policy.standalone_search.is_none());
            assert_eq!(
                started.model_visible_name,
                Some(ToolName::new("web_search_external"))
            );
        }
        let mut result = final_tool_result(started.call_id.as_str(), name, "");
        result.result = tau_proto::ToolOutput::new()
            .custom_header("adapter", adapter)
            .body("body")
            .into_cbor()
            .expect("result");
        h.handle_extension_event_inner(connection, Event::ToolResultReported(result))
            .expect("terminal");
    }
    assert_snippet_result(&mut h, "both-routed");
    h.shutdown().expect("shutdown");
}

#[test]
fn discovery_survives_a_window_with_a_temporary_alias_collision() {
    let dir = TempDir::new().expect("state");
    let mut h = real_shell_harness(dir.path(), Codemode::ExecOnly);
    connect_ready_configured_extension(
        &mut h,
        "inventory",
        "inventory",
        tau_proto::ClientKind::Tool,
    );
    let owner = crate::test_connection_id("inventory");
    let mut fleet = shared_test_tool_spec("fleet_lookup");
    fleet.exec_signature = Some("() -> str".into());
    h.tool_routing.registry.register(&owner, fleet);
    let mut prompt = start_exec_prompt(&mut h, true);
    let cid = prompt.agent_id.clone();
    let baseline = prompt.system_prompt.clone();
    assert!(!baseline.contains("fleet_lookup("));
    assert!(
        baseline
            .lines()
            .any(|line| line.starts_with("exec_command(")
                && line.contains("output_retention: {...}"))
    );
    for index in 1..=2 {
        pressure::finish(&mut h, prompt);
        if index == 1 {
            let mut ordinary = shared_test_tool_spec("tool");
            ordinary.exec_signature = Some("() -> str".into());
            h.tool_routing.registry.register(&owner, ordinary);
        } else {
            assert!(h.tool_routing.registry.unregister(&owner, "tool"));
        }
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("next".into()))
            .expect("dispatch");
        prompt = read_nth_prompt_created(&h, index);
        assert_eq!(prompt.system_prompt, baseline);
        let items = prompt.context.flatten();
        let update = items
            .iter()
            .filter_map(text_part)
            .rfind(|s| s.contains("<tool_availability"))
            .expect("update");
        if index == 1 {
            assert!(
                update.contains("Discovery unavailable")
                    && update.contains("fleet_lookup()")
                    && update.contains("tool()")
                    && update.lines().any(|line| line.contains("exec_command(")
                        && line.contains("retained_rendered_bytes:")
                        && line.contains("; update:")),
                "{update}"
            );
        } else {
            assert!(
                update.contains("Use discovery") && update.contains("Exec family fleet changed"),
                "{update}"
            );
            assert!(!update.contains("no longer available in exec"), "{update}");
        }
    }
    assert_snippet(
        &mut h,
        &prompt,
        "print(await tools.tool(query='fleet'), end='')",
        "fleet_lookup() -> str",
    );
    h.shutdown().expect("shutdown");
}

#[test]
fn registered_family_change_updates_catalog_and_live_discovery() {
    let dir = TempDir::new().expect("state");
    let mut h = real_shell_harness(dir.path(), Codemode::ExecOnly);
    connect_ready_configured_extension(
        &mut h,
        "inventory",
        "inventory",
        tau_proto::ClientKind::Tool,
    );
    let owner = crate::test_connection_id("inventory");
    let register = |h: &mut Harness, name, group: Option<&str>| {
        let mut tool = shared_test_tool_spec(name);
        tool.exec_signature = Some("() -> str".into());
        h.tool_routing.registry.register_with_prompt_fragment(
            &owner,
            tau_core::ToolRegistration {
                tool,
                tool_group: group.map(|group| tau_proto::ToolGroup {
                    name: tau_proto::ToolGroupName::new(group),
                    prompt_fragment: None,
                }),
                prompt_fragment: None,
            },
        );
    };
    register(&mut h, "fleet_lookup", None);
    register(&mut h, "yard_lookup", Some("Vehicles"));
    let prompt = start_exec_prompt(&mut h, true);
    let cid = prompt.agent_id.clone();
    let baseline = prompt.system_prompt.clone();
    pressure::finish(&mut h, prompt);
    register(&mut h, "fleet_lookup", Some("vehicles"));
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("next".into()))
        .expect("dispatch");
    let prompt = read_nth_prompt_created(&h, 1);
    assert_eq!(prompt.system_prompt, baseline);
    let items = prompt.context.flatten();
    let update = items
        .iter()
        .filter_map(text_part)
        .rfind(|s| s.contains("<tool_availability"))
        .expect("update");
    assert!(
        update.contains("Exec family fleet no longer available.")
            && update.contains("Exec family vehicles changed")
            && !update.contains("Exec family Vehicles changed"),
        "{update}"
    );
    assert_snippet(
        &mut h,
        &prompt,
        r#"
assert await tools.tool(query="vehicles") == "fleet_lookup() -> str"
assert await tools.tool(query="Vehicles") == "yard_lookup() -> str"
print("matched", end="")
"#,
        "matched",
    );
    h.shutdown().expect("shutdown");
}

/// Existing journals can contain an answer instead of the next inference.
#[test]
fn exec_restart_distinguishes_tool_result_from_recorded_answer() {
    for accepted in [false, true] {
        let td = TempDir::new().expect("directory");
        let state = td.path().join("state");
        let (prompt, mut records) = {
            let mut h = quiet_provider_harness(&state).expect("harness");
            enable_worker(&mut h, Codemode::Hybrid);
            h.config
                .available_roles
                .get_mut(&h.config.selected_role)
                .expect("role")
                .enable_tools
                .push(ToolName::new("exec"));
            let cid = ensure_test_user_agent(&mut h);
            h.dispatch_prompt_for_agent(&cid, PendingPrompt::human_ui("give answer".into()))
                .expect("dispatch");
            let prompt = read_nth_prompt_created(&h, 0);
            batch(
                &mut h,
                &prompt,
                &[("once", "main", "print('receipt: operation 17 succeeded')")],
            );
            drive(&mut h, 1);

            let records = h
                .session_runtime
                .agent_store
                .snapshot_agent_events_for_test(prompt.agent_id.as_str())
                .expect("history");
            h.shutdown().expect("shutdown");
            (prompt, records)
        };
        wait_for_session_unlock(&state, "s1");
        let id = prompt.agent_id;
        let outer_turn_id = records
            .iter()
            .find_map(|r| match &r.event {
                Event::AgentOuterTurnStarted(start) => Some(start.outer_turn_id.clone()),
                _ => None,
            })
            .expect("open turn");
        let (index, through) = records
            .iter()
            .enumerate()
            .find_map(|(i, r)| match &r.event {
                Event::AgentInferenceDispatchStarted(start)
                    if start.agent_prompt_id != prompt.agent_prompt_id =>
                {
                    Some((i, start.through))
                }
                _ => None,
            })
            .expect("ordinary successor");
        // Cut just before dispatch, optionally substituting a recorded answer.
        records[index].fold_semantics = Default::default();
        records[index].event = Event::AgentExecFinal(tau_proto::AgentExecFinal {
            agent_id: id.clone(),
            agent_prompt_id: prompt.agent_prompt_id,
            outer_turn_id: outer_turn_id.clone(),
            call_id: "once".into(),
            through,
            text: "complete".into(),
        });
        let note = "conversation only";
        if !accepted {
            let result = records[..index]
                .iter_mut()
                .find_map(|r| match &mut r.event {
                    Event::ProviderToolResult(result) => Some(result),
                    _ => None,
                })
                .expect("recorded result");
            result.display = Some(tau_proto::ToolUseState {
                conversation_text: Some(note.into()),
                status: tau_proto::ToolUseStatus::Success,
                status_text: "ok".into(),
                ..Default::default()
            });
        }
        rewrite_agent_records(&state, &id, &records[..index + usize::from(accepted)]);
        for _ in 0..if accepted { 2 } else { 1 } {
            let mut h = quiet_provider_harness_with_start_reason(
                &state,
                tau_proto::SessionStartReason::Resume,
            )
            .expect("restore");
            let events = h
                .session_runtime
                .agent_store
                .snapshot_agent_events_for_test(id.as_str())
                .expect("records");
            assert_eq!(
                events
                    .iter()
                    .filter(|r| matches!(r.event, Event::ProviderToolResult(_)))
                    .count(),
                1
            );
            assert_eq!(
                events
                    .iter()
                    .filter(|r| matches!(r.event, Event::AgentPromptStarted(_)))
                    .count(),
                if accepted { 1 } else { 2 }
            );
            assert_eq!(events.iter().filter(|r| matches!(&r.event, Event::AgentOuterTurnFinished(f) if f.outer_turn_id == outer_turn_id)).count(),usize::from(accepted));
            assert_eq!(
                events
                    .iter()
                    .filter(|r| matches!(r.event, Event::AgentExecFinal(_)))
                    .count(),
                usize::from(accepted)
            );
            assert_eq!(
                event_log_count(&h, |e| matches!(e, Event::ToolStarted(_))),
                0
            );
            if !accepted {
                let prompt = read_nth_prompt_created(&h, 0);
                let context = serde_json::to_string(&prompt.context).expect("context");
                assert!(context.contains("receipt: operation 17 succeeded"));
                assert!(!context.contains(note));
                assert_replayed_conversation_text(&mut h, note);
            }
            h.shutdown().expect("shutdown");
            drop(h);
            wait_for_session_unlock(&state, "s1");
        }
    }
}

fn assert_replayed_conversation_text(h: &mut Harness, note: &str) {
    let sink = connect_test_client(h, "late", tau_proto::ClientKind::Ui);
    let client = crate::test_connection_id("late");
    h.runtime_io
        .bus
        .set_protocol_version(&client, tau_proto::PROTOCOL_VERSION);
    let selectors = vec![EventSelector::Exact(
        tau_proto::EventName::TOOL_RESULT_DISPLAY,
    )];
    h.complete_subscription(&client, selectors.clone(), selectors)
        .expect("subscribe");
    drive_harness_until_history_complete(h);
    let messages: Vec<_> = sink
        .lock()
        .expect("deliveries")
        .iter()
        .filter_map(|frame| {
            let Event::ToolResultDisplay(r) = frame.frame.delivered_event()? else {
                return None;
            };
            r.display.as_ref()?.conversation_text.clone()
        })
        .collect();
    assert_eq!(messages, [note]);
}
