use tau_proto::ToolUseStatus;

use super::*;
use crate::event::HarnessCommand;

fn setup_info(td: &TempDir) -> (Harness, AgentPromptCreated) {
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    enable_worker(&mut h, Codemode::ExecOnly);
    h.install_internal_tool_handlers(crate::worker_builtins::builtin_handlers());
    enable_test_role_tools(
        &mut h,
        &[
            "session_list",
            "self_info",
            "agent_trace_summary",
            "agent_trace_export",
        ],
    );
    let prompt = start_exec_prompt(&mut h, true);
    assert_exclusive_tools(&prompt, ["exec", "wait"]);
    (h, prompt)
}

fn durable(h: &Harness) {
    assert_eq!(
        h.session_runtime
            .persistence_owner
            .as_ref()
            .expect("durable harness")
            .wait_for_latest_durability_for_test(Duration::from_secs(5)),
        tau_core::DurabilityBarrierOutcome::Durable
    );
}

#[test]
fn exclusive_exec_reads_caller_information_without_reexporting_receipts() {
    let td = TempDir::new().expect("state");
    let (mut h, prompt) = setup_info(&td);
    durable(&h);
    batch(
        &mut h,
        &prompt,
        &[
            (
                "outer",
                "main",
                r#"
import asyncio
info, sessions, summary = await asyncio.gather(tools.self_info(), tools.session_list(limit=1), tools.agent_trace_summary(include_descendants=False))
assert isinstance(info, str), info
assert isinstance(sessions, dict), sessions
assert len(sessions['sessions']) <= 1 and isinstance(sessions['scan_truncated'], bool), sessions
assert isinstance(summary, str) and 'wake:' in summary, summary
me = info.split('\n')[0].split(': ')[1]
missing = tools.agent_trace_export(agent_id='missing')
assert await next_update(missing.handle) is None
assert isinstance(await missing, ToolError)
receipt = await tools.agent_trace_export(agent_id=me)
assert isinstance(receipt,dict) and receipt['bytes'] > 0 and not receipt['truncated'], receipt
print(info, end='')
"#,
            ),
            ("saved", "main", "print(receipt['blob'], end='')"),
        ],
    );
    let result = snippet_result(&mut h);
    let output = result.as_text().expect("text");
    assert!(
        output.starts_with(&format!(
            "agent_id: {}\nsession_id: {}\n",
            prompt.agent_id, prompt.session_id
        )),
        "{output}"
    );
    assert!(
        output.contains(&format!("\nmodel: {}\n", prompt.model.model)),
        "{output}"
    );
    let saved = snippet_result_for(&mut h, "saved");
    let key = saved.as_text().expect("blob");
    assert_eq!(key.len(), 24);
    assert!(key.bytes().all(|b| b.is_ascii_hexdigit()));
    let [summary] = nested_calls(&h, "outer", "agent_trace_summary")
        .try_into()
        .expect("one summary");
    let [missing, receipt] = nested_calls(&h, "outer", "agent_trace_export")
        .try_into()
        .expect("two exports");
    let events = event_log_events(&h);
    for (id, target, mode, outcome) in [
        (
            summary,
            prompt.agent_id.as_str(),
            "agent only",
            ToolUseStatus::Success,
        ),
        (missing, "missing", "performance", ToolUseStatus::Error),
        (
            receipt,
            prompt.agent_id.as_str(),
            "performance",
            ToolUseStatus::Success,
        ),
    ] {
        let pending = events
            .iter()
            .find_map(|event| match event {
                Event::ToolProgress(progress) if progress.call_id == id => {
                    assert!(progress.message.is_none());
                    assert!(progress.progress.is_none());
                    progress.display.as_ref()
                }
                _ => None,
            })
            .expect("pending trace row");
        let terminal = events
            .iter()
            .find_map(|event| match event {
                Event::ToolResultDisplay(result) if result.call_id == id => result.display.as_ref(),
                Event::ToolError(error) if error.call_id == id => error.display.as_ref(),
                _ => None,
            })
            .expect("complete trace row");
        for display in [pending, terminal] {
            assert_eq!(display.args, target);
            assert_eq!(display.mode, mode);
            assert_eq!(
                display.parent_call_id.as_ref().map(ToolCallId::as_str),
                Some("outer")
            );
            assert!(display.payload.is_none());
        }
        assert_eq!(pending.status, ToolUseStatus::InProgress);
        assert_eq!(terminal.status, outcome);
        assert_eq!(
            terminal.stats.bytes.is_some(),
            outcome == ToolUseStatus::Success
        );
    }
    assert!(h.tool_routing.tool_runtime.exec_inner_calls.is_empty());
    durable(&h);
    let trace = tau_session_inspect::scoped_agent_trace(
        h.session_runtime.agent_store.agents_dir(),
        &prompt.agent_id,
        &prompt.session_id,
        h.config
            .accepted_harness_settings
            .agent_history
            .trace_export
            .for_reader(&h.session_runtime.project_root),
        tau_session_inspect::ScopedTraceFormat::Tools,
        usize::MAX,
    )
    .expect("tools trace");
    let jsonl = String::from_utf8(trace.bytes).expect("jsonl");
    let saved = jsonl
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("record"))
        .find(|r| r["call_id"] == "saved")
        .expect("later exec");
    assert_eq!(saved["status"], "ok");
    assert_eq!(saved["terminal_resolution"], "resolved");
    assert!(saved.get("output").is_none());
    assert!(!jsonl.contains(key));
    h.shutdown().expect("shutdown");
}

#[test]
fn pending_info_reads_settle_after_outer_completion_and_unload() {
    let td = TempDir::new().expect("state");
    let (mut h, prompt) = setup_info(&td);
    durable(&h);
    batch(
        &mut h,
        &prompt,
        &[(
            "outer",
            "main",
            "a = tools.session_list()\nb = tools.agent_trace_summary()\nprint('queued', end='')",
        )],
    );
    // Hold the actual off-loop replies until the VM and agent are gone.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut replies = vec![];
    while replies.len() < 2
        || !event_log_contains_any_source(
            &h,
            |event| matches!(event,Event::ProviderToolResult(r) if r.call_id.as_str()=="outer"),
        )
    {
        let event = h.recv_event_until(deadline).expect("pending read");
        match event {
            HarnessEvent::Command(
                cmd @ (HarnessCommand::TraceCompleted(_)
                | HarnessCommand::SessionDiscoveryCompleted(_)),
            ) => replies.push(cmd),
            other => h.handle_runtime_event(other, &mut 0).expect("event"),
        }
    }
    h.remove_agent_after_prompt_closure(&prompt.agent_id);
    assert!(h.runtime_io.codemode.is_empty());
    assert_eq!(h.tool_routing.tool_runtime.exec_inner_calls.len(), 2);
    for cmd in replies {
        h.handle_harness_command(cmd).expect("late completion");
    }
    assert!(h.tool_routing.tool_runtime.exec_inner_calls.is_empty());
    h.shutdown().expect("shutdown");
}
