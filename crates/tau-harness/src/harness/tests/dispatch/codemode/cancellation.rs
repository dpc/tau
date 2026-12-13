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
    assert!(prompt.system_prompt.contains("cancel(*, handle: int"));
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
            "job = tools.shell_command(command='sleep 30')\n'launched'",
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
    batch(
        &mut h,
        &prompt,
        &[(
            "outer",
            "main",
            &r#"
denied = wait(tools.cancel(tool_call_id='CHILD'))
assert denied.message == 'cancel-failed' and 'unknown-tool-call' in str(denied.details)
assert 'capacity' in wait(tools.shell_command(command='false')).message
try:
    tools.cancel(handle=job, tool_call_id='CHILD')
    assert False
except RuntimeError:
    pass
assert wait(tools.cancel(handle=job, timeout=300)) == {}
assert wait(tools.cancel(handle=job)) == {}
assert wait(job).cancelled
assert select([job]) is None
try:
    tools.cancel(handle=job)
    assert False
except RuntimeError:
    pass
'cancelled'
"#
            .replace("CHILD", child.as_str()),
        )],
    );
    while h
        .next_tool_cancellation_deadline()
        .is_none_or(|t| t > Instant::now())
    {
        callback(&mut h);
    }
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
assert wait(tools.cancel(tool_call_id='queued')) == {}
'scheduled'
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
