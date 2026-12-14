mod trace;

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::Path;

use serde_json::{Value, json};
use trace::{Evidence, Tool, Trace};

use crate::marker::{Log, read_log};
use crate::rollup::{Counts, LOG_PATH, count};
use crate::source::{self, Source};

fn artifact(dir: &Path, name: &str) -> (&'static str, Value) {
    match source::open(dir, Path::new(name)) {
        Ok(file) => match serde_json::from_reader::<_, Value>(file) {
            Ok(value) if value.is_object() => ("read", value),
            _ => ("invalid", Value::Null),
        },
        Err(status) => (status.label(), Value::Null),
    }
}

fn session_id(value: &Value) -> Option<&str> {
    value.as_str().filter(|id| {
        !matches!(*id, "" | "." | "..")
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    })
}

fn runner_exit(dir: &Path) -> (&'static str, Option<u8>) {
    let file = match source::open(dir, Path::new("runner-exit-status")) {
        Ok(file) => file,
        Err(status) => return (status.label(), None),
    };
    let mut text = String::new();
    if file.take(16).read_to_string(&mut text).is_err() {
        return ("read_error", None);
    }
    match text.trim().parse::<u8>() {
        Ok(code) if text.len() < 16 => ("read", Some(code)),
        _ => ("invalid", None),
    }
}

/// Compare saved rejection observations and saved task grades without changing
/// either.
pub(crate) fn score(dir: &Path, verified: bool) -> Result<Value, String> {
    if !fs::metadata(dir).is_ok_and(|metadata| metadata.is_dir()) {
        return Err("trial directory is missing or unreadable".into());
    }
    let (run_source, run) = artifact(dir, "run.json");
    let (result_source, result) = artifact(dir, "result.json");
    let (grades_source, grades) = artifact(dir, "grades.json");
    let (exit_source, exit) = runner_exit(dir);
    let ephemeral = result["ephemeral"] == true || run["suite"] == "status";
    let session = session_id(&result["session_id"]);
    let agent = result["agent_id"].as_str().filter(|id| !id.is_empty());
    let log = if let Some(session) = session.filter(|_| !ephemeral) {
        read_log(
            dir,
            &Path::new("state/sessions").join(session).join(LOG_PATH),
            None,
        )
    } else {
        Log::default()
    };
    let performance = Trace::read(dir, agent, Evidence::Performance);
    let compact = Trace::read(dir, agent, Evidence::Compact);
    let SessionScore {
        matched,
        correlations,
        outer_statuses,
    } = correlate(&log, &performance, &compact);
    let evidence = if ephemeral {
        "not_applicable_ephemeral"
    } else if !log.attempts.is_empty() {
        "observed"
    } else if matches!(log.source, Source::Read) {
        "none_observed"
    } else {
        "unavailable"
    };
    let grade_checks: BTreeMap<_, _> = grades
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(name, value)| value.as_bool().map(|ok| (name, ok)))
        .collect();
    Ok(json!({
        "trial_attempts": 1,
        "run": {
            "suite": run["suite"].as_str(),
            "case": run["case"].as_str(),
            "route": run["route"].as_str(),
            "codemode": run["codemode"].as_bool().map(Value::Bool)
                .or_else(|| run["codemode"].as_str().map(|s| json!(s))),
            "binary_sha256": run["binary_sha256"].as_str(),
            "fixture_sha256": run["fixture_sha256"].as_str(),
        },
        "task": {
            "ok": result["ok"].as_bool(),
            "runner_exit_status": exit,
            "saved_grade_checks": grade_checks,
        },
        "coverage": {
            "evidence": evidence,
            "instrumentation": if ephemeral { "not_applicable" }
                               else if verified { "operator_verified" } else { "unverified" },
            "run": run_source,
            "result": result_source,
            "grades": grades_source,
            "runner_exit_status": exit_source,
            "valid_session_id": session.is_some(),
            "agent_id_available": agent.is_some(),
            "log": log.source,
            "malformed_marker_lines": log.malformed,
            "performance_trace": performance.source,
            "compact_calls": compact.source,
        },
        "session_markers": count(&log).report(),
        "matched_trial_markers": matched.report(),
        "correlation_by_outer_ref": correlations,
        "matched_outer_statuses": outer_statuses,
    }))
}

#[derive(Default)]
struct SessionScore {
    /// Rejection rows with a confirmed reference and layer.
    matched: Counts,
    /// Evidence outcomes counted per ref (or ref/layer when layers differ).
    correlations: BTreeMap<&'static str, u64>,
    /// Status of the affected matching declarations, not of the rejected
    /// attempt.
    outer_statuses: BTreeMap<&'static str, u64>,
}

fn correlate(log: &Log, performance: &Trace, compact: &Trace) -> SessionScore {
    let mut score = SessionScore::default();
    for (call, kinds) in &log.attempts {
        let compact_call = compact.call(call);
        let performance_call = performance.call(call);
        let foreign = performance.foreign(call) || compact.foreign(call);
        if performance.ambiguous(call)
            || compact.ambiguous(call)
            || (foreign && compact_call.or(performance_call).is_some())
        {
            *score.correlations.entry("ambiguous_ref").or_default() += 1;
            continue;
        }
        let Some(row) = compact_call.or(performance_call) else {
            let reason = if foreign {
                "wrong_agent"
            } else {
                "unmatched_ref"
            };
            *score.correlations.entry(reason).or_default() += 1;
            continue;
        };
        let mut matched = BTreeMap::new();
        let mut skipped = None;
        for (&kind, &attempts) in kinds {
            match (kind.is_nested(), row.tool) {
                (true, Tool::Other) => skipped = Some("nested_parent_not_exec"),
                (true, Tool::Unknown) => skipped = Some("nested_parent_unverified"),
                _ => {
                    matched.insert(kind, attempts);
                }
            }
        }
        if let Some(reason) = skipped {
            *score.correlations.entry(reason).or_default() += 1;
        }
        if !matched.is_empty() {
            score.matched.add(&matched);
            *score.correlations.entry("matched").or_default() += 1;
            *score.outer_statuses.entry(row.status).or_default() += 1;
        }
    }
    score
}
