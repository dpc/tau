//! Exercise `tau exec` through the public CLI, supervised provider, and
//! journal.

use std::process::Command;

use nix::sys::signal::{Signal, kill};
use nix::sys::stat::Mode;
use nix::unistd::{Pid, mkfifo};

use super::*;

/// Input failures precede path resolution; plain success remains answer-only.
#[test]
fn exec_input_error_and_plain_answer() -> Result<(), Box<dyn std::error::Error>> {
    let scenario = scenario(vec![ScenarioActionV2::Text {
        user_text: "<user source=\"ui\">\nplain\n</user>".to_owned(),
        response: "done".to_owned(),
    }]);
    let fixture = GateFixture::new(&scenario, Path::new(FAKE_PROVIDER))?;
    let output = fixture
        .command(None)
        .args(["exec", "--json", "-"])
        .output()?;
    assert!(!output.status.success());
    let error: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(error["error"]["kind"], "invalid_input");
    assert!(error["invocation_elapsed_us"].is_u64());
    assert!(error.get("state_dir").is_none());
    let output = fixture.command(None).args(["exec", "plain"]).output()?;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"done\n");
    fixture.complete();
    Ok(())
}

/// Neither a closed nor a full stderr pipe can take away a valid answer.
#[test]
fn exec_progress_preserves_result_on_stderr_backpressure() -> Result<(), Box<dyn std::error::Error>>
{
    use std::io::ErrorKind;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;

    for closed in [true, false] {
        let scenario = scenario(vec![ScenarioActionV2::Text {
            user_text: "<user source=\"ui\">\nplain\n</user>".to_owned(),
            response: "done".to_owned(),
        }]);
        let fixture = GateFixture::new(&scenario, Path::new(FAKE_PROVIDER))?;
        let (reader, mut writer) = UnixStream::pair()?;
        let _reader = (!closed).then_some(reader);
        if !closed {
            writer.set_nonblocking(true)?;
            loop {
                if let Err(err) = writer.write_all(&[0; 4096]) {
                    assert_eq!(err.kind(), ErrorKind::WouldBlock);
                    break;
                }
            }
            writer.set_nonblocking(false)?;
        }
        let export = fixture.tau_state().join("exec.jsonl");
        let mut child = fixture
            .command(None)
            .args(["exec", "--json", "--accounting-file"])
            .arg(&export)
            .arg("plain")
            .stdout(Stdio::piped())
            .stderr(Stdio::from(OwnedFd::from(writer)))
            .spawn()?;
        let deadline = Instant::now() + DEADLINE;
        while child.try_wait()?.is_none() {
            if Instant::now() >= deadline {
                child.kill()?;
                child.wait()?;
                panic!("stalled progress blocked exec completion");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let output = child.wait_with_output()?;
        assert!(output.status.success(), "{output:?}");
        let result: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(result["answer"], "done");
        assert!(export.metadata()?.len() > 0);
        fixture.complete();
    }
    Ok(())
}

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
    let export = fixture.tau_state().join("exec.jsonl");
    let mut child = fixture
        .command(None)
        .args(["exec", "--accounting-file"])
        .arg(&export)
        .args(["-r", DUMMY_ROLE, "--json", "--timeout", "15s", TASK])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let _open_stdin = child.stdin.take().expect("stdin stays open");
    let output = child.wait_with_output()?;
    assert!(output.status.success(), "{output:?}");
    let result: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert!(result["invocation_elapsed_us"].is_u64());
    assert_eq!(result["ok"], true);
    assert_eq!(result["ephemeral"], false);
    let dir = Path::new(result["state_dir"].as_str().expect("state root"));
    assert_eq!(dir, fixture.tau_state());
    assert_eq!(result["answer"], ANSWER);
    assert!(result.get("error").is_none());
    let session_id: SessionId = result["session_id"].as_str().expect("session id").parse()?;
    let durable = DurableSnapshot::load(&fixture.tau_state(), &session_id)?;
    assert_eq!(result["agent_id"], durable.agent_id.as_str());
    let stats = fixture
        .base_command()
        .args([
            "session",
            "stats",
            "--session",
            session_id.as_str(),
            "--sessions-dir",
        ])
        .arg(dir.join("sessions"))
        .output()?;
    assert!(stats.status.success(), "{stats:?}");
    let trace = fixture
        .base_command()
        .args([
            "agent",
            "trace",
            durable.agent_id.as_str(),
            "--include-descendants",
            "--format",
            "agent-performance-jsonl",
            "--agents-dir",
        ])
        .arg(dir.join("agents"))
        .output()?;
    assert!(trace.status.success(), "{trace:?}");
    assert_eq!(trace.stdout, std::fs::read(export)?);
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
    assert!(result["invocation_elapsed_us"].is_u64());
    assert_eq!(result["answer"], "private answer");
    assert_eq!(result["ephemeral"], true);
    assert!(result.get("state_dir").is_none());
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

/// Global ephemeral mode leaves explicit agent state available without session
/// membership.
#[test]
fn exec_retains_relative_agent_root_when_ephemeral() -> Result<(), Box<dyn std::error::Error>> {
    let scenario = scenario(vec![ScenarioActionV2::Text {
        user_text: "<user source=\"ui\">\ntrial\n</user>".to_owned(),
        response: "done".to_owned(),
    }]);
    let fixture = GateFixture::new(&scenario, Path::new(FAKE_PROVIDER))?;
    let mut command = fixture.command(None);
    let expected = command
        .get_current_dir()
        .expect("fixture cwd")
        .join("trial-state");
    let output = command
        .args([
            "--ephemeral",
            "--harness-state-dir",
            "trial-state",
            "--harness-config-dir",
        ])
        .arg(fixture.harness_config_dir())
        .args(["exec", "--nested=isolated", "--json", "trial"])
        .output()?;
    assert!(output.status.success(), "{output:?}");
    let result: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(result["ephemeral"], true);
    assert_eq!(result["state_dir"], expected.to_str().expect("UTF-8 root"));
    assert!(
        expected
            .join("agents")
            .join(result["agent_id"].as_str().expect("agent id"))
            .join("events.cbor")
            .exists()
    );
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
    assert!(result["invocation_elapsed_us"].is_u64());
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
    assert!(result["invocation_elapsed_us"].is_u64());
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
    assert!(result["invocation_elapsed_us"].is_u64());
    assert_eq!(result["ok"], false);
    assert_eq!(result["error"]["kind"], "timeout");
    assert!(result.get("answer").is_none());
    assert!(
        result["agent_id"].is_string(),
        "must time out after admission: {result}"
    );
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains("prompt accepted"), "{stderr}");
    assert!(stderr.contains("exec deadline elapsed"), "{stderr}");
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
    assert!(result["invocation_elapsed_us"].is_u64());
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
    assert!(result["invocation_elapsed_us"].is_u64());
    assert_eq!(result["error"]["kind"], "timeout");
    assert!(result.get("session_id").is_none());
    assert!(result.get("state_dir").is_none());
    assert!(
        result["invocation_elapsed_us"]
            .as_u64()
            .expect("elapsed micros")
            >= 100_000
    );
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
    assert!(result["invocation_elapsed_us"].is_u64());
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

/// Malformed JSON and schema violations each consume one fresh turn; only
/// the validated result is exposed to the script.
#[test]
fn exec_schema_corrections() -> Result<(), Box<dyn std::error::Error>> {
    for (json, final_text) in [
        (false, "42"),
        (true, "43"),
        (true, r#""last-private""#),
        (false, r#""last-private""#),
    ] {
        let instruction = r#"Return exactly one JSON value with unique object keys as your final answer, without Markdown or explanation. JSON Schema: {"type":"integer"}"#;
        let action = |task: &str, response: &str| ScenarioActionV2::Text {
            user_text: format!("<user source=\"ui\">\n{task}\n\n{instruction}\n</user>"),
            response: response.to_owned(),
        };
        let correction = |number: u8, reason: &str| {
            format!(
                "tau exec correction {number}/2: {reason}. Correct the answer using prior work. Do not repeat the task or actions."
            )
        };
        let task = ":skill";
        let scenario = scenario(vec![
            action(task, "!private"),
            action(
                &correction(1, "invalid JSON at line 1, column 1"),
                r#""private""#,
            ),
            action(
                &correction(2, r#"type failed at schema path "/type""#),
                final_text,
            ),
        ]);
        let fixture = GateFixture::new(&scenario, Path::new(FAKE_PROVIDER))?;
        let schema = fixture.tau_state().join("schema.json");
        let mut command = fixture.command(None);
        command
            .args(["exec", "--timeout", "15s", "--require-response-schema"])
            .arg(&schema);
        if json {
            command.arg("--json");
        }
        command.arg(task);
        std::fs::write(&schema, r#"{"type":"integer"}"#)?;
        let output = command.output()?;
        assert!(!String::from_utf8_lossy(&output.stdout).contains("last-private"));
        assert!(!String::from_utf8_lossy(&output.stderr).contains("last-private"));
        let progress = String::from_utf8_lossy(&output.stderr);
        assert!(
            progress.contains(concat!(
                "prompt accepted\n",
                "invalid response; correction requested (1/2)\n",
                "invalid response; correction requested (2/2)\n",
            )),
            "{progress}"
        );
        let ok = final_text.starts_with('4');
        assert_eq!(output.status.success(), ok, "{output:?}");
        if json {
            let result: serde_json::Value = serde_json::from_slice(&output.stdout)?;
            assert_eq!(result["ok"], ok, "{result}");
            if ok {
                assert_eq!(result["answer"], final_text);
            } else {
                assert_eq!(
                    result["error"]["kind"], "response_schema_mismatch",
                    "{result}"
                );
                assert!(result.get("answer").is_none());
            }
            let session_id: SessionId =
                result["session_id"].as_str().expect("session id").parse()?;
            let durable = DurableSnapshot::load(&fixture.tau_state(), &session_id)?;
            assert_eq!(result["agent_id"], durable.agent_id.as_str());
            assert_eq!(
                durable
                    .agent_events
                    .iter()
                    .filter(|record| matches!(record.event, Event::AgentOuterTurnFinished(_)))
                    .count(),
                3
            );
            assert_reaped(&fixture, &session_id)?;
        } else if ok {
            assert_eq!(output.stdout, b"42\n");
        } else {
            assert!(output.stdout.is_empty());
            assert!(String::from_utf8(output.stderr)?.contains("after 3 attempts"));
        }
        fixture.complete();
    }
    Ok(())
}

/// One provider tool call can settle the entire CLI request. A schema mismatch
/// alone requires a second inference, in a fresh turn with the first in
/// history.
#[cfg(feature = "codemode-integration-tests")]
#[test]
fn exec_finish_settles_before_schema_validation() -> Result<(), Box<dyn std::error::Error>> {
    for (schema_type, expected) in [("string", r#""restart succeeded""#), ("integer", "17")] {
        let schema = format!(r#"{{"type":"{schema_type}"}}"#);
        let user_text = |task: &str| {
            format!(
                "<user source=\"ui\">\n{task}\n\nReturn exactly one JSON value with unique object keys as your final answer, without Markdown or explanation. JSON Schema: {schema}\n</user>"
            )
        };
        let task = "check restart";
        let mut actions = vec![ScenarioActionV2::ExecFinish {
            user_text: user_text(task),
        }];
        if schema_type == "integer" {
            actions.push(ScenarioActionV2::ExecFinishCorrection {
                user_text: user_text(r#"tau exec correction 1/2: type failed at schema path "/type". Correct the answer using prior work. Do not repeat the task or actions."#),
            });
        }
        let turns = actions.len();
        let fixture = GateFixture::new(&scenario(actions), Path::new(FAKE_PROVIDER))?;
        let config_path = fixture.harness_config_dir().join("harness.yaml");
        let mut config: serde_json::Value = serde_json::from_slice(&std::fs::read(&config_path)?)?;
        config["codemode"] = true.into();
        let role = &mut config["agents"]["role_groups"]["e2e"]["roles"][DUMMY_ROLE];
        role["tools"] = serde_json::json!(["exec", DUMMY_TOOL, "status"]);
        role["required_tools"] = serde_json::json!([DUMMY_TOOL]);
        std::fs::write(config_path, serde_json::to_vec(&config)?)?;
        let path = fixture.tau_state().join("schema.json");
        std::fs::write(&path, schema)?;
        let output = fixture
            .command(None)
            .args([
                "exec",
                "--role",
                DUMMY_ROLE,
                "--json",
                "--timeout",
                "15s",
                "--require-response-schema",
            ])
            .arg(path)
            .arg(task)
            .output()?;
        assert!(output.status.success(), "{output:?}");
        let result: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(result["answer"], expected);
        let session_id: SessionId = result["session_id"].as_str().expect("session id").parse()?;
        assert_reaped(&fixture, &session_id)?;
        let durable = DurableSnapshot::load(&fixture.tau_state(), &session_id)?;
        assert_exec_finish_turns(&durable, turns);
        let mut agents = tau_core::AgentStore::open(fixture.tau_state().join("agents"))?;
        let tree = agents
            .load_agent(durable.agent_id.as_str())?
            .expect("cold replay");
        assert!(tree.pending_inference_continuation().is_none());
        fixture.complete();
    }
    Ok(())
}

/// The canonical provider terminal stays a tool call. Only the selected
/// foreground result gains a distinct final, before the matching turn closes.
#[cfg(feature = "codemode-integration-tests")]
fn assert_exec_finish_turns(durable: &DurableSnapshot, turns: usize) {
    let events = durable
        .agent_events
        .iter()
        .map(|record| &record.event)
        .filter(|event| {
            matches!(
                event,
                Event::AgentPromptStarted(_)
                    | Event::ProviderResponseFinished(_)
                    | Event::ProviderToolResult(_)
                    | Event::AgentExecFinal(_)
                    | Event::AgentOuterTurnFinished(_)
            )
        })
        .collect::<Vec<_>>();
    let [
        Event::AgentPromptStarted(prompt),
        Event::ProviderResponseFinished(response),
        Event::ProviderToolResult(result),
        Event::AgentExecFinal(answer),
        Event::AgentOuterTurnFinished(end),
        rest @ ..,
    ] = events.as_slice()
    else {
        panic!("unexpected exec turn: {events:?}");
    };
    assert_eq!(
        response.stop_reason,
        tau_proto::ProviderStopReason::ToolCalls
    );
    assert_eq!(response.agent_prompt_id, prompt.agent_prompt_id);
    assert_eq!(result.tool_name.as_str(), "exec");
    assert_eq!(result.kind, tau_proto::ToolResultKind::Final);
    assert_eq!(result.call_id.as_str(), "exec-finish");
    assert_eq!(answer.call_id, result.call_id);
    assert_eq!(answer.agent_prompt_id, prompt.agent_prompt_id);
    assert_eq!(answer.text, r#""restart succeeded""#);
    assert_eq!(prompt.outer_turn_id.as_ref(), Some(&answer.outer_turn_id));
    assert_eq!(end.outer_turn_id, answer.outer_turn_id);
    if turns == 1 {
        assert!(rest.is_empty(), "{rest:?}");
    } else {
        assert!(
            matches!(rest, [Event::AgentPromptStarted(next), Event::ProviderResponseFinished(reply), Event::AgentOuterTurnFinished(done)]
            if next.outer_turn_id.as_ref() == Some(&done.outer_turn_id)
            && next.agent_prompt_id == reply.agent_prompt_id
            && reply.stop_reason == tau_proto::ProviderStopReason::EndTurn
            && done.outer_turn_id != end.outer_turn_id)
        );
    }
}
