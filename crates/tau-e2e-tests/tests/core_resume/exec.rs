//! Exercise `tau exec` through the public CLI, supervised provider, and
//! journal.

use std::process::Command;

use nix::sys::signal::{Signal, kill};
use nix::sys::stat::Mode;
use nix::unistd::{Pid, mkfifo};

use super::*;

/// The argument is literal, stdin is untouched, and the tool continuation and
/// correlated settlement survive a cold read after one JSON result.
#[test]
fn exec_json_reports_the_settled_tool_turn() -> Result<(), Box<dyn std::error::Error>> {
    const TASK: &str = ":skill";
    const ANSWER: &str = "literal task complete\nthrough the tool";
    let call_id = ToolCallId::new("exec-dummy");
    let scenario = scenario(vec![
        ScenarioActionV2::DummyToolCall {
            user_text: "<user source=\"ui\">\n:skill\n</user>".to_owned(),
            call_id: call_id.clone(),
        },
        ScenarioActionV2::DummyToolResult {
            user_text: "<user source=\"ui\">\n:skill\n</user>".to_owned(),
            call_id,
            response: ANSWER.to_owned(),
        },
    ]);
    let fixture = GateFixture::new(&scenario, Path::new(FAKE_PROVIDER))?;
    let mut child = fixture
        .command(None)
        .args(["exec", "-r", DUMMY_ROLE, "--json", "--timeout", "15s", TASK])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let _open_stdin = child.stdin.take().expect("stdin stays open");
    let output = child.wait_with_output()?;
    assert!(output.status.success(), "{output:?}");
    let result: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(result["ok"], true);
    assert_eq!(result["answer"], ANSWER);
    assert!(result.get("error").is_none());
    let session_id: SessionId = result["session_id"].as_str().expect("session id").parse()?;
    let durable = DurableSnapshot::load(&fixture.tau_state(), &session_id)?;
    assert_eq!(result["agent_id"], durable.agent_id.as_str());
    let chain = durable
        .agent_events
        .iter()
        .filter_map(|record| match &record.event {
            Event::AgentOuterTurnStarted(turn) => Some((true, &turn.outer_turn_id)),
            Event::AgentOuterTurnFinished(turn) => Some((false, &turn.outer_turn_id)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(matches!(&chain[..], [(true, start), (false, finish)] if start == finish));
    assert_reaped(&fixture, &session_id)?;
    fixture.complete();
    Ok(())
}

/// Isolated state disappears, but the explicitly requested accounting survives.
#[test]
fn exec_exports_private_accounting() -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt;
    let scenario = scenario(vec![ScenarioActionV2::TextWithUsage {
        user_text: "<user source=\"ui\">\nprivate task\n</user>".to_owned(),
        response: "private answer".to_owned(),
    }]);
    let fixture = GateFixture::new(&scenario, Path::new(FAKE_PROVIDER))?;
    let path = fixture.tau_state().join("trial.jsonl");
    let output = fixture
        .command(None)
        .arg("--harness-config-dir")
        .arg(fixture.harness_config_dir())
        .args([
            "exec",
            "--nested=isolated",
            "--ephemeral",
            "--json",
            "--timeout",
            "15s",
            "private task",
            "--accounting-file",
        ])
        .arg(&path)
        .output()?;
    assert!(output.status.success(), "{output:?}");
    let result: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(result["answer"], "private answer");
    assert_eq!(path.metadata()?.permissions().mode() & 0o077, 0);
    let trace = std::fs::read_to_string(path)?;
    assert!(!trace.contains("private task") && !trace.contains("private answer"));
    let rows = trace
        .lines()
        .map(serde_json::from_str::<serde_json::Value>)
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(rows[0]["root_agent_id"], result["agent_id"]);
    let prompt = rows
        .iter()
        .find(|row| row["record_type"] == "provider_prompt")
        .expect("prompt");
    assert!(prompt["outer_turn_id"].is_string());
    assert_eq!(prompt["final_status_disposition"], "accepted");
    assert!(prompt["prompt_sent_tokens"].as_u64().expect("sent tokens") > 0);
    assert!(prompt.get("retry_successor_agent_prompt_id").is_none());
    fixture.complete();
    Ok(())
}

/// Publication must not replace another trial's accounting.
#[test]
fn exec_accounting_refuses_existing_file() -> Result<(), Box<dyn std::error::Error>> {
    let scenario = scenario(vec![ScenarioActionV2::Text {
        user_text: "<user source=\"ui\">\ntrial\n</user>".to_owned(),
        response: "done".to_owned(),
    }]);
    let fixture = GateFixture::new(&scenario, Path::new(FAKE_PROVIDER))?;
    let path = fixture.tau_state().join("existing");
    std::fs::write(&path, "previous")?;
    let output = fixture
        .command(None)
        .args([
            "exec",
            "--json",
            "--timeout",
            "15s",
            "trial",
            "--accounting-file",
        ])
        .arg(&path)
        .output()?;
    assert!(!output.status.success());
    let result: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(result["error"]["kind"], "accounting_failed", "{result}");
    assert_eq!(std::fs::read_to_string(path)?, "previous");
    fixture.complete();
    Ok(())
}

/// Explicit stdin preserves its framing and JSON reports a provider failure
/// with the identities established before the failure.
#[test]
fn exec_json_stdin_reports_provider_failure() -> Result<(), Box<dyn std::error::Error>> {
    let scenario = scenario(vec![ScenarioActionV2::Error {
        user_text: "<user source=\"ui\">\nfail after admission\n</user>".to_owned(),
        failure_kind: tau_proto::ProviderFailureKind::Unknown,
        error: "synthetic exec failure".to_owned(),
    }]);
    let fixture = GateFixture::new(&scenario, Path::new(FAKE_PROVIDER))?;
    let mut child = fixture
        .command(None)
        .args([
            "exec",
            "-r",
            DUMMY_ROLE,
            "--json",
            "--timeout",
            "15s",
            "-",
            "--accounting-file",
        ])
        .arg(fixture.tau_state().join("missing/file"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .expect("prompt stdin")
        .write_all(b"fail after admission\n")?;
    let output = child.wait_with_output()?;
    assert!(!output.status.success(), "{output:?}");
    let result: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(result["ok"], false);
    assert_eq!(result["error"]["kind"], "provider_failed");
    assert!(result.get("answer").is_none());
    assert!(result["agent_id"].is_string());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains("synthetic exec failure"));
    assert!(stderr.contains("accounting export failed"));
    assert_reaped(
        &fixture,
        &result["session_id"].as_str().expect("session id").parse()?,
    )?;
    fixture.complete();
    Ok(())
}

/// A held provider turn cannot outlive its CLI deadline or emit partial output.
#[test]
fn exec_timeout_reaps_its_active_harness() -> Result<(), Box<dyn std::error::Error>> {
    const TASK: &str = "hold for timeout";
    let scenario = scenario(vec![ScenarioActionV2::HoldUntilCancel {
        user_text: format!("<user source=\"ui\">\n{TASK}\n</user>"),
        timeout_ms: 10_000,
    }]);
    let fixture = GateFixture::new(&scenario, Path::new(FAKE_PROVIDER))?;
    let output = fixture
        .command(None)
        .args([
            "exec",
            "--json",
            "--timeout",
            "5s",
            TASK,
            "--accounting-file",
        ])
        .arg(fixture.tau_state().join("timeout.jsonl"))
        .output()?;
    assert!(!output.status.success(), "{output:?}");
    let result: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(result["ok"], false);
    assert_eq!(result["error"]["kind"], "timeout");
    assert!(result.get("answer").is_none());
    assert!(
        result["agent_id"].is_string(),
        "must time out after admission: {result}"
    );
    let trace = std::fs::read_to_string(fixture.tau_state().join("timeout.jsonl"))?;
    assert!(trace.contains(r#""record_type":"provider_prompt""#));
    assert!(fixture.trace()?.contains("hold_ready"));
    assert_reaped(
        &fixture,
        &result["session_id"].as_str().expect("session id").parse()?,
    )?;
    fixture.complete();
    Ok(())
}

/// A signal interrupts a turn that reached the provider and reaps its harness.
#[test]
fn exec_interrupt_reaps_its_active_harness() -> Result<(), Box<dyn std::error::Error>> {
    const TASK: &str = "hold for signal";
    let scenario = scenario(vec![ScenarioActionV2::HoldUntilCancel {
        user_text: format!("<user source=\"ui\">\n{TASK}\n</user>"),
        timeout_ms: 10_000,
    }]);
    let fixture = GateFixture::new(&scenario, Path::new(FAKE_PROVIDER))?;
    let child = fixture
        .command(None)
        .args(["exec", "--json", "--timeout", "8s", TASK])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if fixture
            .trace()
            .is_ok_and(|trace| trace.contains("hold_ready"))
        {
            kill(Pid::from_raw(child.id().try_into()?), Signal::SIGINT)?;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let output = child.wait_with_output()?;
    assert!(!output.status.success(), "{output:?}");
    let result: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(result["error"]["kind"], "interrupted", "{result}");
    assert!(result["agent_id"].is_string(), "{result}");
    assert_reaped(
        &fixture,
        &result["session_id"].as_str().expect("session id").parse()?,
    )?;
    fixture.complete();
    Ok(())
}

/// Reading explicit stdin shares the same deadline even while the pipe is open.
#[test]
fn exec_timeout_bounds_stdin_before_startup() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("unadmitted");
    let mut child = Command::new(env!("CARGO_BIN_EXE_tau-e2e-cli"))
        .env_clear()
        .envs(tau_test_support::llvm_profile_environment())
        .args([
            "exec",
            "--json",
            "--timeout",
            "100ms",
            "-",
            "--accounting-file",
        ])
        .arg(&path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let _open_stdin = child.stdin.take().expect("stdin stays open");
    let output = child.wait_with_output()?;
    assert!(!output.status.success(), "{output:?}");
    let result: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(result["error"]["kind"], "timeout");
    assert!(result.get("session_id").is_none());
    assert!(!path.exists());
    Ok(())
}

/// A config read blocked in startup cannot swallow the process deadline.
#[test]
fn exec_timeout_bounds_settings_io() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let config = temp.path().join("config.yaml");
    mkfifo(&config, Mode::S_IRUSR)?;
    let mut child = Command::new(env!("CARGO_BIN_EXE_tau-e2e-cli"))
        .env_clear()
        .envs(tau_test_support::llvm_profile_environment())
        .env("HOME", temp.path())
        .arg("--harness-config-file")
        .arg(config)
        .args(["exec", "--json", "--timeout", "100ms", "task"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while child.try_wait()?.is_none() {
        if Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            panic!("blocked config read outlived the exec deadline");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let output = child.wait_with_output()?;
    assert!(!output.status.success(), "{output:?}");
    let result: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(result["error"]["kind"], "timeout", "{result}");
    assert!(result.get("session_id").is_none(), "{result}");
    Ok(())
}

fn scenario(actions: Vec<ScenarioActionV2>) -> ScenarioV2 {
    ScenarioV2::new(
        "exec",
        vec![ScenarioLaneV2 {
            ctx_id: "dynamic-ui-prompt".to_owned(),
            actions,
        }],
    )
}

fn assert_reaped(
    fixture: &GateFixture,
    session_id: &SessionId,
) -> Result<(), Box<dyn std::error::Error>> {
    fixture.require_boot_gone(session_id.as_str())
}
