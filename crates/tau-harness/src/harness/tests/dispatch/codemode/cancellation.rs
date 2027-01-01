use super::*;

fn fixture(td: &TempDir) -> (Harness, AgentPromptCreated) {
    let mut h = real_shell_harness(td.path(), Codemode::ExecOnly);
    h.install_internal_tool_handlers(crate::worker_builtins::builtin_handlers());
    h.config
        .available_roles
        .get_mut(&h.config.selected_role)
        .expect("role")
        .enable_tools
        .push(ToolName::new("cancel"));
    h.runtime_io.codemode.set_nested_call_limit_for_test(1);
    let prompt = start_exec_prompt(&mut h, true);
    assert!(
        prompt
            .system_prompt
            .contains("cancel(*, handle: int = ..., tool_call_id: str = ..., timeout: int = 0);")
    );
    (h, prompt)
}

#[test]
fn cancel_live_handle_at_capacity_replaces_delay_and_delivers_one_real_terminal() {
    let td = TempDir::new().expect("test state");
    let (mut h, prompt) = fixture(&td);
    batch(
        &mut h,
        &prompt,
        &[(
            "launch",
            "main",
            "job = tools.exec_command(cmd='sleep 30')\nprint('launched', end='')",
        )],
    );
    assert_eq!(
        snippet_result_for(&mut h, "launch").as_text(),
        Some("launched")
    );
    let child = nested_calls(&h, "launch", "gpt_shell")
        .pop()
        .expect("live shell");
    let prompt = read_nth_prompt_created(&h, 1);
    let accepted_at = Instant::now();
    h.tool_routing
        .tool_runtime
        .cancellation
        .fixed_acceptance_time = Some(accepted_at);
    batch(
        &mut h,
        &prompt,
        &[(
            "outer",
            "main",
            &r#"
denied = await tools.cancel(tool_call_id='CHILD')
assert denied.message == 'cancel-failed' and 'unknown-tool-call' in str(denied.details)
assert 'capacity' in (await tools.exec_command(cmd='false')).message
try:
    tools.cancel(handle=job.handle, tool_call_id='CHILD')
    assert False
except RuntimeError:
    pass
assert await tools.cancel(handle=job.handle, timeout=31536001) is None
assert await tools.cancel(handle=job.handle) is None
assert (await job).cancelled
assert await next_update(job.handle) is None
try:
    tools.cancel(handle=job.handle)
    assert False
except RuntimeError:
    pass
print('cancelled', end='')
"#
            .replace("CHILD", child.as_str()),
        )],
    );
    let mut saw_capped_deadline = false;
    while h
        .next_tool_cancellation_deadline()
        .is_none_or(|t| t > Instant::now())
    {
        callback(&mut h);
        if let Some(deadline) = h.next_tool_cancellation_deadline()
            && deadline > Instant::now()
        {
            assert_eq!(deadline, accepted_at + Duration::from_secs(31_536_000));
            saw_capped_deadline = true;
        }
    }
    assert!(saw_capped_deadline);
    h.process_tool_cancellation_deadlines(Instant::now());
    assert_snippet_result(&mut h, "cancelled");
    assert_eq!(nested_calls(&h, "outer", "cancel").len(), 3);
    assert!(h.next_tool_cancellation_deadline().is_none());
    h.shutdown().expect("shutdown");
}

#[test]
fn cancel_other_owned_outer_call_but_not_self() {
    let td = TempDir::new().expect("test state");
    let (mut h, prompt) = fixture(&td);
    batch(
        &mut h,
        &prompt,
        &[
            (
                "outer",
                "main",
                r#"
try:
    tools.cancel(tool_call_id='outer')
    assert False
except RuntimeError:
    pass
assert await tools.cancel(tool_call_id='queued') is None
print('scheduled', end='')
"#,
            ),
            ("queued", "main", "assert False"),
        ],
    );
    while h.next_tool_cancellation_deadline().is_none() {
        callback(&mut h);
    }
    h.process_tool_cancellation_deadlines(Instant::now());
    assert_snippet_result(&mut h, "scheduled");
    assert!(event_log_contains_any_source(
        &h,
        |e| matches!(e, Event::ToolCancelled(r) if r.call_id.as_str()=="queued")
    ));
    h.shutdown().expect("shutdown");
}

#[test]
fn invalid_tool_call_markers_count_caught_attempts_under_the_outer_declaration() {
    let td = TempDir::new().expect("test state");
    let (mut h, prompt) = fixture(&td);
    let cid = ensure_test_user_agent(&mut h);
    let code = r#"
try:
    import_tool('functions', 'private_missing')
    assert False
except RuntimeError:
    pass
for i in range(2):
    try:
        tools.exec_command(cmd=['private_value'])
        assert False
    except RuntimeError:
        pass
try:
    tools.cancel(handle=1, tool_call_id='private_target')
    assert False
except RuntimeError:
    pass
try:
    tools.cancel(handle=1)
    assert False
except RuntimeError:
    pass
print('caught', end='')
"#;
    let rows = invalid_tool_call::markers(|| assert_snippet(&mut h, &prompt, code, "caught"));
    let call = h
        .persisted_tool_call_ref(&cid, &"outer".into())
        .expect("outer declaration");
    assert_eq!(
        rows,
        ["schema", "schema", "cancel_selector"].map(|reason| format!(
            "invalid_tool_call_v1:nested:exec_only:{reason}:{}:0",
            call.declaration
        ))
    );
    h.shutdown().expect("shutdown");
}
