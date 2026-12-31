//! Exercise the real custom tool through the worker and shell extension.

use tau_config::settings::ShellToolStyle;
use tau_proto::{ToolFormat, ToolType};

use super::*;

fn select_codex_patch(h: &mut Harness) {
    h.config.tool_policy.default_shell_tool_style = Some(ShellToolStyle::Codex);
    h.provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("fixture model")
        .supported_tool_types
        .push(ToolType::Custom);
}

fn python_string(s: &str) -> String {
    serde_json::to_string(s).expect("test string literal")
}

fn add_file(path: &Path) -> String {
    format!(
        "*** Begin Patch\n*** Add File: {}\n+patched\n*** End Patch",
        path.display()
    )
}

#[test]
fn bare_apply_patch_binding_and_call_follow_the_role_grant() {
    for granted in [true, false] {
        let state = TempDir::new().expect("test state");
        let mut h = real_shell_harness(state.path(), Codemode::ExecOnly);
        select_codex_patch(&mut h);
        if !granted {
            h.config
                .available_roles
                .get_mut(&h.config.selected_role)
                .expect("role")
                .disable_tools
                .push(ToolName::new("apply_patch"));
        }
        let prompt = start_exec_prompt(&mut h, true);
        assert_exclusive_tools(&prompt, ["exec", "wait"]);
        assert_eq!(
            advertises_bare_alias(&prompt.system_prompt, "apply_patch"),
            granted
        );
        assert_eq!(
            prompt
                .system_prompt
                .contains("result = await apply_patch(patch)"),
            granted
        );
        assert_eq!(
            prompt
                .system_prompt
                .contains("apply_patch(patch: str) -> str"),
            granted
        );
        assert!(!prompt.system_prompt.contains("apply_patch(*, patch: str)"));

        let direct = state.path().join("direct.txt");
        let bound = state.path().join("bound.txt");
        let direct_patch = python_string(&add_file(&direct));
        let bound_patch = python_string(&add_file(&bound));
        let code = if granted {
            format!(
                r#"
for invoke in [
    lambda: tools.apply_patch(1),
    lambda: tools.apply_patch({{"patch": {direct_patch}}}),
    lambda: tools.apply_patch({direct_patch}, {bound_patch}),
    lambda: tools.apply_patch({direct_patch}, patch={bound_patch}),
    lambda: tools.exec_command("echo not a patch"),
]:
    try:
        invoke()
        assert False, "invalid positional arguments"
    except TypeError:
        pass
try:
    tools.apply_patch(input={direct_patch})
    assert False, "input= is not a patch argument"
except RuntimeError:
    pass
assert (await apply_patch({direct_patch})).startswith("A ")
p = apply_patch
assert (await p(patch={bound_patch})).startswith("A ")
patch_again = import_tool("functions", "apply_patch")
assert (await patch_again({direct_patch})).message == "patch-target-exists"
assert (await tools.apply_patch({bound_patch})).message == "patch-target-exists"
print("done", end='')
"#
            )
        } else {
            format!(
                r#"
try:
    await apply_patch({direct_patch})
    assert False, "call should be denied"
except RuntimeError as exc:
    assert "tool not enabled" in str(exc), exc
try:
    p = apply_patch
    assert False, "binding should be denied"
except RuntimeError as exc:
    assert "tool not enabled" in str(exc), exc
print("done", end='')
"#
            )
        };
        assert_snippet(&mut h, &prompt, &code, "done");
        assert_eq!(
            nested_calls(&h, "outer", "apply_patch").len(),
            if granted { 4 } else { 0 }
        );
        for file in [direct, bound] {
            if granted {
                assert_eq!(std::fs::read_to_string(file).expect("patched"), "patched\n");
            } else {
                assert!(!file.exists());
            }
        }
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn positional_patch_text_does_not_reach_an_ordinary_tool_with_the_same_name() {
    let state = TempDir::new().expect("test state");
    let mut h = quiet_provider_harness(state.path()).expect("harness");
    enable_worker(&mut h, Codemode::ExecOnly);
    connect_ready_configured_extension(&mut h, "fixture", "fixture", tau_proto::ClientKind::Tool);
    let mut spec = shared_test_tool_spec("apply_patch");
    spec.exec_signature = Some("(text: str) -> str".into());
    spec.parameters = Some(serde_json::json!({"type": "string"}));
    h.tool_routing
        .registry
        .register(&crate::test_connection_id("fixture"), spec);
    let prompt = start_exec_prompt(&mut h, true);
    assert!(advertises_bare_alias(&prompt.system_prompt, "apply_patch"));
    assert!(
        !prompt
            .system_prompt
            .contains("result = await apply_patch(patch)")
    );
    let code = r#"
try:
    await tools.apply_patch("not a patch tool")
    assert False, "the ordinary tool should reject positional arguments"
except RuntimeError as exc:
    assert "keyword arguments only" in str(exc), exc
print("done", end='')
"#;
    assert_snippet(&mut h, &prompt, code, "done");
    assert!(nested_calls(&h, "outer", "apply_patch").is_empty());
    h.shutdown().expect("shutdown");
}

#[test]
fn nested_patch_alias_applies_exact_text_and_reports_partial_changes() {
    let state = TempDir::new().expect("test state");
    let mut h = real_shell_harness(state.path(), Codemode::ExecOnly);
    select_codex_patch(&mut h);
    let registry = &mut h.tool_routing.registry;
    let backing = registry
        .resolve_provider("apply_patch")
        .expect("patch")
        .clone();
    let mut aliased = backing.tool;
    assert_eq!(aliased.tool_type, ToolType::Custom);
    assert!(matches!(
        aliased.format,
        Some(ToolFormat::Grammar {
            syntax: tau_proto::ToolGrammarSyntax::Lark,
            ..
        })
    ));
    aliased.model_visible_name = Some(ToolName::new("patch_files"));
    assert!(
        registry
            .register(&backing.connection_id, aliased)
            .errors
            .is_empty()
    );
    let prompt = start_exec_prompt(&mut h, true);
    assert_exclusive_tools(&prompt, ["exec", "wait"]);
    assert!(
        prompt
            .system_prompt
            .contains("patch_files(*, patch: str) -> str")
    );

    let first = state.path().join("first.txt");
    let partial = state.path().join("partial.txt");
    let before_mismatch = state.path().join("before.txt");
    let mismatch = format!(
        "*** Begin Patch\n*** Add File: {}\n+kept\n*** Update File: {}\n@@\n-absent\n+changed\n*** End Patch",
        before_mismatch.display(),
        first.display()
    );
    let patch = add_file(&first);
    let partial_patch = format!(
        "*** Begin Patch\n*** Add File: {}\n+kept\n*** Add File: {}\n+must not overwrite\n*** End Patch",
        partial.display(),
        first.display()
    );
    let code = format!(
        r#"p = import_tool("functions", "patch_files")
try:
    import_tool("functions", "apply_patch")
    assert False
except RuntimeError:
    pass
try:
    p({patch})
    assert False, "the renamed patch still takes only keyword arguments"
except TypeError:
    pass
for args in [{{}}, {{"patch": 1}}, {{"patch": {patch}, "extra": True}}]:
    try:
        p(**args)
        assert False
    except RuntimeError as e:
        assert "exactly one keyword argument" in str(e), str(e)
assert await p(patch={patch}) == "A " + {first}
bad = await p(patch="not a patch")
assert isinstance(bad, ToolError), bad
assert isinstance(bad.details, str) and bad.details
assert (await p(patch={patch})).details == {{"path": {first}}}
r = await p(patch={partial_patch})
assert r.message == "patch-target-exists", r
assert r.details["path"] == {first}
assert r.details["partial_changes"] == [{{"status": "A", "path": {partial}}}], r.details
d = (await p(patch={mismatch})).details
assert d["partial_changes"] == [{{"status": "A", "path": {before_mismatch}}}], d
assert d["path"] == {first}
assert "Failed to find expected lines" in d["body"] and ":\nabsent" in d["body"], d
print("patched", end='')
"#,
        patch = python_string(&patch),
        first = python_string(first.to_str().expect("path")),
        partial_patch = python_string(&partial_patch),
        partial = python_string(partial.to_str().expect("path")),
        mismatch = python_string(&mismatch),
        before_mismatch = python_string(before_mismatch.to_str().expect("path")),
    );
    let rows = invalid_tool_call::markers(|| assert_snippet(&mut h, &prompt, &code, "patched"));
    assert_eq!(rows.len(), 3);
    assert!(
        rows.iter()
            .all(|row| row.starts_with("invalid_tool_call_v1:nested:exec_only:patch_shape:"))
    );
    assert_eq!(std::fs::read_to_string(&first).expect("added"), "patched\n");
    assert_eq!(
        std::fs::read_to_string(&before_mismatch).expect("added"),
        "kept\n"
    );
    assert_eq!(
        std::fs::read_to_string(&partial).expect("partial"),
        "kept\n"
    );
    let calls = nested_calls(&h, "outer", "apply_patch");
    assert_eq!(
        calls.len(),
        5,
        "invalid keyword maps must not reach the shell"
    );
    assert!(event_log_contains_any_source(&h, |event| matches!(event,
        Event::ToolStarted(s) if s.call_id == calls[0]
            && s.model_visible_name.as_ref().is_some_and(|name| name.as_str() == "patch_files")
            && s.arguments.as_text() == Some(patch.as_str())
    )));
    assert!(event_log_contains_any_source(&h, |event| matches!(event,
        Event::ToolResult(r) if r.call_id == calls[0]
            && r.tool_type == ToolType::Custom && r.tool_name.as_str() == "patch_files"
    )));
    h.shutdown().expect("shutdown");
}

#[test]
fn nested_patch_preserves_partial_effects_with_large_diagnostics() {
    let state = TempDir::new().expect("test state");
    let mut h = real_shell_harness(state.path(), Codemode::ExecOnly);
    select_codex_patch(&mut h);
    let prompt = start_exec_prompt(&mut h, true);
    // ~29 KiB of paths appear in both the direct summary and structured
    // changes. The second receipt plus context exceeds the old 64 KiB limit.
    let target = h.session_runtime.project_root.join("target");
    std::fs::write(&target, "original\n").expect("target");
    let deep = h
        .session_runtime
        .project_root
        .join(format!("{}/", "b".repeat(199)).repeat(10));
    std::fs::create_dir_all(&deep).expect("deep directory");
    std::fs::write(deep.join("target"), "original\n").expect("deep target");
    let code = r#"prefix = ('a' * 199 + '/') * 5
patch = '*** Begin Patch\n'
for i in range(29):
    patch += '*** Add File: ' + prefix + str(i) + '\n+created\n'
patch += '*** Update File: target\n@@\n-' + 'x' * 4200 + '\n+wrong\n*** End Patch'
r = await tools.apply_patch(patch=patch)
assert r.details and len(r.details['partial_changes']) == 29, r.message
assert 'context truncated' in r.details['body']
assert r.details['partial_changes'][-1]['path'] == prefix + '28'
deep = ('b' * 199 + '/') * 10 + 'target'
second = patch.replace(prefix, ('c' * 199 + '/') * 5).replace('File: target', 'File: ' + deep)
r = await tools.apply_patch(patch=second)
assert r.details and len(r.details['partial_changes']) == 29, r.message
assert r.details['path'].endswith(deep)
assert 'context truncated' in r.details['body']
print('recovered', end='')
"#;
    assert_snippet(&mut h, &prompt, code, "recovered");
    let dir = h
        .session_runtime
        .project_root
        .join(format!("{}/", "a".repeat(199)).repeat(5));
    assert_eq!(std::fs::read_dir(dir).expect("applied").count(), 29);
    assert_eq!(
        std::fs::read_to_string(target).expect("target"),
        "original\n"
    );
    h.shutdown().expect("shutdown");
}

#[test]
fn nested_patch_respects_manual_lock_coverage() {
    let state = TempDir::new().expect("test state");
    let mut h = lock_loss::boot_locking_shell(state.path(), tau_proto::SessionStartReason::Initial);
    enable_worker(&mut h, Codemode::ExecOnly);
    select_codex_patch(&mut h);
    let covered = state.path().join("covered");
    std::fs::create_dir(&covered).expect("lock directory");
    let covered_file = covered.join("file.txt");
    let uncovered = state.path().join("outside.txt");
    let patch = format!(
        "*** Begin Patch\n*** Add File: {}\n+inside\n*** Add File: {}\n+outside\n*** End Patch",
        covered_file.display(),
        uncovered.display()
    );
    let code = format!(
        r#"assert await tools.dir_lock(command="update", directory={covered}) == {{}}
duplicate = (await tools.dir_lock(command="update", directory={covered})).details
assert duplicate["blocking_directory"] == {covered} and "Unlock" in duplicate["body"]
r = await tools.apply_patch(patch={patch})
assert isinstance(r, ToolError), r
assert r.message == "dir-lock-outside-coverage", r
assert r.details["blocking_directory"] == {covered}, r.details
assert r.details["requested_directory"] == {root}, r.details
assert "Release" in r.details["body"]
assert await tools.dir_lock(command="unlock", directory={covered}) == {{}}
print("blocked", end='')
"#,
        covered = python_string(covered.to_str().expect("path")),
        root = python_string(state.path().to_str().expect("path")),
        patch = python_string(&patch),
    );
    let prompt = start_exec_prompt(&mut h, true);
    assert_snippet(&mut h, &prompt, &code, "blocked");
    assert!(!covered_file.exists());
    assert!(!uncovered.exists());
    h.shutdown().expect("shutdown");
}

#[test]
fn lock_queued_patch_survives_cancellation_of_its_waiting_snippet() {
    let state = TempDir::new().expect("test state");
    let mut h = lock_loss::boot_locking_shell(state.path(), tau_proto::SessionStartReason::Initial);
    enable_worker(&mut h, Codemode::ExecOnly);
    select_codex_patch(&mut h);
    let lock_dir = python_string(state.path().to_str().expect("path"));
    let holder = start_exec_prompt(&mut h, true);
    assert_snippet(
        &mut h,
        &holder,
        &format!(
            "assert await tools.dir_lock(command='update', directory={lock_dir}) == {{}}\nprint('held', end='')"
        ),
        "held",
    );
    let holder_next = read_nth_prompt_created(&h, 1);
    let waiter = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    finish_test_agent_context_wait(&mut h, &waiter);
    h.dispatch_prompt_for_agent(&waiter, PendingPrompt::user("patch a file".into()))
        .expect("dispatch waiter");
    let waiter_prompt = read_nth_prompt_created(&h, 2);
    let file = state.path().join("queued.txt");
    let code = format!(
        "pending = tools.apply_patch(patch={})\nevent = await next_update(pending.handle)\nassert 'waiting for directory lock' in event['update']['message']\nawait pending",
        python_string(&add_file(&file))
    );
    batch(&mut h, &waiter_prompt, &[("wait-patch", "main", &code)]);
    for _ in 0..3 {
        callback(&mut h);
    }
    let [child]: [ToolCallId; 1] = nested_calls(&h, "wait-patch", "apply_patch")
        .try_into()
        .expect("queued patch");
    assert!(!file.exists());
    h.publish_tool_cancel_request_for(&waiter, None, "wait-patch".into())
        .expect("cancel snippet");
    h.process_tool_cancellation_deadlines(Instant::now());
    lock_loss::pump_until(&mut h, |h| {
        event_log_contains_any_source(
            h,
            |event| matches!(event, Event::ToolCancelled(r) if r.call_id.as_str() == "wait-patch"),
        )
    });
    let waiter_next = read_nth_prompt_created(&h, 3);
    let release =
        format!("assert await tools.dir_lock(command='unlock', directory={lock_dir}) == {{}}");
    batch(&mut h, &holder_next, &[("release", "main", &release)]);
    snippet_result_for(&mut h, "release");
    batch(
        &mut h,
        &waiter_next,
        &[("recover", "main", "print(await pending, end='')")],
    );
    assert_eq!(
        snippet_result_for(&mut h, "recover").as_text(),
        Some(format!("A {}", file.display()).as_str())
    );
    assert!(event_log_contains_any_source(&h, |event| matches!(event,
        Event::ToolResult(r) if r.call_id == child && r.tool_type == ToolType::Custom
    )));
    assert!(event_log_contains_any_source(&h, |event| matches!(event,
        Event::ToolResultDisplay(r) if r.call_id == child
            && r.display.as_ref().and_then(|display| display.parent_call_id.as_ref())
                .is_some_and(|parent| parent.as_str() == "wait-patch")
    )));
    assert_eq!(
        std::fs::read_to_string(&file).expect("patched"),
        "patched\n"
    );
    h.shutdown().expect("shutdown");
}

#[test]
fn intercepted_patch_start_keeps_custom_terminal_and_does_not_edit() {
    let state = TempDir::new().expect("test state");
    let mut h = real_shell_harness(state.path(), Codemode::ExecOnly);
    select_codex_patch(&mut h);
    let prompt = start_exec_prompt(&mut h, true);
    let path = state.path().join("intercepted.txt");
    let code = format!(
        "p = import_tool('functions', 'apply_patch')\nprint((await p(patch={})).message, end='')",
        python_string(&add_file(&path))
    );
    batch(&mut h, &prompt, &[("outer", "main", &code)]);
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
    assert_snippet_result(&mut h, "nested tool start was rejected");
    assert!(h.tool_routing.tool_runtime.exec_inner_calls.is_empty());
    assert!(nested_calls(&h, "outer", "apply_patch").is_empty());
    assert!(event_log_contains_any_source(&h, |event| matches!(event,
        Event::ToolError(e) if e.tool_name.as_str() == "apply_patch"
            && e.tool_type == ToolType::Custom && e.message.contains("start was rejected")
            && e.display.as_ref().and_then(|display| display.parent_call_id.as_ref())
                .is_some_and(|parent| parent.as_str() == "outer")
    )));
    assert!(!path.exists());
    h.shutdown().expect("shutdown");
}
