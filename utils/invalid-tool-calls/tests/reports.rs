use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::{Value, json};

const A: &str = "11111111111111111111111111111111";
const B: &str = "22222222222222222222222222222222";
const C: &str = "33333333333333333333333333333333";
const D: &str = "44444444444444444444444444444444";
const E: &str = "55555555555555555555555555555555";
const F: &str = "66666666666666666666666666666666";
const DATE: &str = "2026-12-14T00:00:00Z";
const LOG: &str = "state/sessions/owned/logs/tau-harness.log";

fn write(root: &Path, path: &str, content: impl AsRef<[u8]>) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn marker(at: &str, kind: &str, call: &str, index: &str) -> String {
    format!(
        "{at}  INFO tau_harness::invalid_tool_call: invalid_tool_call_v1:{kind}:{call}:{index}\n"
    )
}

fn report(args: &[&str]) -> (String, Value) {
    let output = Command::new(env!("CARGO_BIN_EXE_invalid-tool-calls"))
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output);
    let text = String::from_utf8(output.stdout).unwrap();
    let value = serde_json::from_str(&text).unwrap();
    (text, value)
}

#[test]
fn weekly_counts_rows_but_deduplicates_outer_refs_within_each_session() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let nested = marker(DATE, "nested:hybrid:schema", A, "0");
    let log = [
        marker("2026-12-13T23:59:59.999Z", "nested:hybrid:schema", A, "0"),
        nested.clone(),
        nested.clone(),
        marker(
            "2026-12-20T23:59:59.999999999Z",
            "outer:traditional:schema",
            B,
            "4294967295",
        ),
        marker("2026-12-21T00:00:00Z", "nested:hybrid:schema", A, "0"),
        format!("{DATE}  INFO unrelated: secret {nested}"),
        marker(DATE, "outer:hybrid:patch_shape", B, "0"),
        marker(DATE, "outer:hybrid:schema", B, "4294967296"),
        format!("{} secret\n", nested.trim_end()),
        nested.trim_end().to_owned(),
    ]
    .concat();
    write(root, "s1/logs/tau-harness.log", log);
    write(root, "s2/logs/tau-harness.log", &nested);
    fs::create_dir(root.join("s3")).unwrap();
    write(
        root,
        "s4/logs/tau-harness.log",
        format!("{DATE}  INFO tau_harness::invalid_tool_call:"),
    );
    write(
        root,
        "s5/logs/tau-harness.log",
        format!("{DATE}  INFO tau_harness::invalid_tool_call::other: {nested}"),
    );
    write(root, "s2/logs/extension.log", &nested);
    let (text, result) = report(&["weekly", root.to_str().unwrap(), "2026-12-14", "2026-12-21"]);
    assert!(!text.contains(A) && !text.contains("secret"));
    assert_eq!(result["coverage"]["logs_read"], 4);
    assert_eq!(result["coverage"]["missing_logs"], 1);
    assert_eq!(result["coverage"]["malformed_marker_lines"], 5);
    assert_eq!(result["session_markers"]["observed_rejections"], 4);
    assert_eq!(result["session_markers"]["affected_outer_refs"], 3);
    assert_eq!(result["session_markers"]["buckets"][0]["attempts"], 3);
}

fn compact(
    owner: &str,
    reference: &str,
    index: u32,
    tool: &str,
    status: &str,
    resolution: &str,
) -> Value {
    json!({
        "record_type": "call", "agent_id": owner, "journal_seq": 1,
        "call": {"declaration": reference, "item_index": index},
        "tool": tool, "call_id": "reused-provider-id",
        "arguments": {"secret": "sentinel"}, "output": "private",
        "status": status, "terminal_resolution": resolution,
    })
}

fn performance(root: &Path, rows: impl IntoIterator<Item = Value>) {
    let header = json!({"record_type":"header", "root_agent_id":"owner",
                       "schema":"tau.agent_performance", "schema_version":0, "content_included":false});
    let summary = json!({"record_type":"agent_summary", "agent_id":"owner"});
    let rows: Vec<_> = std::iter::once(header)
        .chain(rows)
        .chain([summary])
        .collect();
    write(root, "accounting.jsonl", jsonl(&rows));
}

fn accounted(reference: &str, cause: &str) -> Value {
    json!({
        "record_type": "tool_call", "agent_id": "owner", "journal_seq": 1,
        "call": {"declaration": reference, "item_index": 0}, "status": "completed",
        "terminal_journal_seq": 2, "cause": {"kind": cause},
    })
}

fn jsonl(rows: &[Value]) -> String {
    rows.iter().map(|value| format!("{value}\n")).collect()
}

fn trial(root: &Path, suite: &str, session: &str) {
    write(
        root,
        "run.json",
        json!({"suite": suite, "case": "skills", "route": "profile/model",
                                 "binary_sha256": "binary", "fixture_sha256": "fixture"})
        .to_string(),
    );
    write(
        root,
        "result.json",
        json!({"agent_id":"owner", "session_id": session,
                                    "ok":false, "answer":"sentinel"})
        .to_string(),
    );
}

#[test]
fn score_keeps_task_grade_and_attempt_evidence_separate() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    trial(root, "parallel", "owned");
    let grades = r#"{"answer":false,"unchanged":true,"private":"sentinel"}"#;
    write(root, "grades.json", grades);
    write(root, "runner-exit-status", "1\n");
    let nested = "nested:hybrid:schema";
    let outer = "outer:hybrid:schema";
    write(
        root,
        LOG,
        [
            marker(DATE, nested, A, "0"),
            marker(DATE, nested, A, "0"),
            marker(DATE, nested, A, "1"),
            marker(DATE, outer, B, "0"),
            marker(DATE, nested, C, "0"),
            marker(DATE, outer, D, "0"),
            marker(DATE, outer, E, "0"),
            marker(DATE, nested, E, "0"),
            marker(DATE, outer, F, "0"),
        ]
        .concat(),
    );
    write(
        root,
        "calls.jsonl",
        jsonl(&[
            compact("owner", A, 0, "exec", "ok", "resolved"),
            compact("owner", A, 1, "shell", "ok", "resolved"),
            compact("owner", B, 0, "shell", "incomplete", "resolved"),
            compact("other", C, 0, "exec", "ok", "resolved"),
            compact("owner", D, 0, "exec", "ok", "resolved"),
            compact("owner", D, 0, "exec", "ok", "resolved"),
        ]),
    );
    performance(root, [accounted(E, "tool_error"), accounted(F, "unknown")]);
    let (text, result) = report(&[
        "score-trial",
        root.to_str().unwrap(),
        "--instrumentation-verified",
    ]);
    assert_eq!(result["task"]["ok"], false);
    assert_eq!(result["task"]["runner_exit_status"], 1);
    assert_eq!(result["coverage"]["runner_exit_status"], "read");
    assert_eq!(
        result["task"]["saved_grade_checks"],
        json!({"answer":false,"unchanged":true})
    );
    assert_eq!(result["session_markers"]["observed_rejections"], 9);
    assert_eq!(result["matched_trial_markers"]["observed_rejections"], 5);
    assert_eq!(result["matched_trial_markers"]["affected_outer_refs"], 4);
    assert_eq!(
        result["matched_outer_statuses"],
        json!({"ok":1,"error":1,"terminal_resolved_call_incomplete":1,"terminal_present_tool_status_unknown":1})
    );
    assert_eq!(
        result["correlation_by_outer_ref"],
        json!({
            "matched":4, "wrong_agent":1, "ambiguous_ref":1,
            "nested_parent_not_exec":1, "nested_parent_unverified":1,
        })
    );
    assert_eq!(result["coverage"]["instrumentation"], "operator_verified");
    for private in [A, "sentinel", "private", "reused-provider-id", "owned"] {
        assert!(
            !text.contains(private),
            "unexpected private input: {private}"
        );
    }
    assert_eq!(
        fs::read_to_string(root.join("grades.json")).unwrap(),
        grades
    );
}

#[test]
fn score_reports_missing_unverified_and_ephemeral_coverage() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let score = || report(&["score-trial", root.to_str().unwrap()]).1;
    trial(root, "parallel", "../owned");
    write(root, LOG, marker(DATE, "outer:hybrid:schema", B, "0"));
    assert_eq!(score()["coverage"]["log"], "not_selected");
    trial(root, "parallel", "owned");
    fs::remove_file(root.join(LOG)).unwrap();
    assert_eq!(score()["coverage"]["log"], "missing");
    write(root, LOG, "no markers here\n");
    write(root, "accounting.jsonl", r#"{"record_type":"header"}"#);
    let result = score();
    assert_eq!(result["coverage"]["evidence"], "none_observed");
    assert_eq!(result["coverage"]["instrumentation"], "unverified");
    assert_eq!(result["coverage"]["runner_exit_status"], "missing");
    assert_eq!(
        result["coverage"]["performance_trace"],
        "invalid_header_or_agent"
    );
    trial(root, "status", "owned");
    assert_eq!(score()["coverage"]["evidence"], "not_applicable_ephemeral");
}

#[test]
fn foreign_only_compact_trace_vetoes_selected_reference() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    trial(root, "parallel", "owned");
    write(root, LOG, marker(DATE, "outer:hybrid:schema", A, "0"));
    write(
        root,
        "calls.jsonl",
        jsonl(&[compact("other", A, 0, "exec", "ok", "resolved")]),
    );
    performance(root, [accounted(A, "completed")]);
    let (_, result) = report(&["score-trial", root.to_str().unwrap()]);
    assert_eq!(result["coverage"]["compact_calls"], "no_selected_calls");
    assert_eq!(
        result["correlation_by_outer_ref"],
        json!({"ambiguous_ref":1})
    );
    assert_eq!(result["matched_trial_markers"]["observed_rejections"], 0);
}

#[cfg(unix)]
#[test]
fn skips_symlinks_below_selected_root() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    trial(root, "parallel", "owned");
    let sessions = root.join("state/sessions");
    write(
        root,
        "state/sessions/real/logs/tau-harness.log",
        marker(DATE, "outer:hybrid:schema", A, "0"),
    );
    symlink("real", sessions.join("owned")).unwrap();
    fs::create_dir_all(sessions.join("linked_file/logs")).unwrap();
    symlink(
        "../../real/logs/tau-harness.log",
        sessions.join("linked_file/logs/tau-harness.log"),
    )
    .unwrap();
    fs::create_dir_all(sessions.join("linked_dir")).unwrap();
    symlink("../real/logs", sessions.join("linked_dir/logs")).unwrap();
    let (_, weekly) = report(&[
        "weekly",
        sessions.to_str().unwrap(),
        "2026-12-14",
        "2026-12-21",
    ]);
    assert_eq!(weekly["coverage"]["logs_read"], 1);
    assert_eq!(weekly["coverage"]["skipped_non_regular"], 3);
    assert_eq!(weekly["session_markers"]["observed_rejections"], 1);
    let (_, trial) = report(&["score-trial", root.to_str().unwrap()]);
    assert_eq!(trial["coverage"]["log"], "skipped_non_regular");
    assert_eq!(trial["coverage"]["evidence"], "unavailable");
}
