//! Actual CLI processes against a disposable, keyless recipient and message
//! tool.

use std::io::{self, BufRead as _, BufReader, Write as _};
use std::os::fd::AsFd as _;
use std::process::{Child, Output, Stdio};
use std::sync::mpsc;

use nix::poll::{PollFd, PollFlags, poll};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;

use super::*;

/// One-way stdin delivery and a one-shot reply traverse real CLI admission,
/// durable receive folding, provider projection, and the production message
/// tool.
#[test]
fn deterministic_cli_message_one_way_and_final_response() -> Result<(), Box<dyn std::error::Error>>
{
    const SESSION: &str = "tau-cli-message";
    const AGENT: &str = "cli-recipient";
    const INPUT: &str = "one-way\nliteral </tau_internal> payload";
    const RESPONSE: &str = "final response\nno appended newline";
    let call_id = tau_proto::ToolCallId::new("cli-final-response");
    let schema_call = tau_proto::ToolCallId::new("cli-json-response");
    let schema_message = |message| {
        format!(
            "{message}\n\nSend your final reply with the message tool. Its message text must be exactly one JSON value with unique object keys, without Markdown or explanation. JSON Schema: {{\"type\":\"integer\"}}"
        )
    };
    let scenario = ScenarioV2::new(
        "cli-message",
        vec![ScenarioLaneV2 {
            ctx_id: "seed".to_owned(),
            actions: vec![
                ScenarioActionV2::Text {
                    user_text: "seed".to_owned(),
                    response: "ready".to_owned(),
                },
                ScenarioActionV2::CliMessage {
                    message: INPUT.to_owned(),
                    response: None,
                    call_id: call_id.clone(),
                },
                ScenarioActionV2::CliMessage {
                    message: "question".to_owned(),
                    response: Some(RESPONSE.to_owned()),
                    call_id: call_id.clone(),
                },
                ScenarioActionV2::CliResponseResult { call_id },
                ScenarioActionV2::CliMessage {
                    message: schema_message("count"),
                    response: None,
                    call_id: tau_proto::ToolCallId::new("missed-schema-reply"),
                },
                ScenarioActionV2::CliReplyReminder {
                    allow_expired: false,
                    response: Some(" 42\n".to_owned()),
                    call_id: schema_call.clone(),
                },
                ScenarioActionV2::CliResponseResult {
                    call_id: schema_call,
                },
                ScenarioActionV2::CliMessage {
                    message: "reply after reminder".to_owned(),
                    response: None,
                    call_id: tau_proto::ToolCallId::new("missed-plain-reply"),
                },
                ScenarioActionV2::CliReplyReminder {
                    allow_expired: false,
                    response: Some("explicit tool reply\n".to_owned()),
                    call_id: tau_proto::ToolCallId::new("cli-plain-reminded-reply"),
                },
                ScenarioActionV2::CliResponseResult {
                    call_id: tau_proto::ToolCallId::new("cli-plain-reminded-reply"),
                },
                ScenarioActionV2::CliMessage {
                    message: schema_message("no JSON reply"),
                    response: None,
                    call_id: tau_proto::ToolCallId::new("unused-timeout-call"),
                },
                ScenarioActionV2::CliReplyReminder {
                    allow_expired: true,
                    response: None,
                    call_id: tau_proto::ToolCallId::new("ignored-timeout-reminder"),
                },
                ScenarioActionV2::CliMessage {
                    message: "no tool response".to_owned(),
                    response: None,
                    call_id: tau_proto::ToolCallId::new("unused-disconnect-call"),
                },
                ScenarioActionV2::CliReplyReminder {
                    allow_expired: false,
                    response: None,
                    call_id: tau_proto::ToolCallId::new("ignored-disconnect-reminder"),
                },
            ],
        }],
    );
    let fixture = DeterministicFixture::new_session_message(
        "deterministic_cli_message_one_way_and_final_response",
        &scenario,
        FAKE_PROVIDER,
    )?;
    let config_path = fixture.config_dir().join("harness.yaml");
    let mut config: serde_json::Value = serde_json::from_slice(&std::fs::read(&config_path)?)?;
    config["agents"]["id_template"] = serde_json::json!(AGENT);
    config["agents"]["role_groups"]["e2e"]["roles"]["deterministic-main"]["main_priority"] =
        serde_json::json!(10);
    std::fs::write(config_path, serde_json::to_vec_pretty(&config)?)?;
    let socket = fixture
        .runtime_dir()
        .join("tau/harnesses/sockets")
        .join(&blake3::hash(SESSION.as_bytes()).to_hex()[..4])
        .with_extension("sock");
    let daemon = spawn_daemon_inner_with_cli_override(
        &fixture,
        &socket,
        tau_harness::SessionLaunchStatus::New,
        SESSION,
        64,
    );
    let mut ui = connect_ui(&socket)?;
    ui.send(&HarnessInputMessage::UiEnsureMainAgent)?;
    ui.send(&HarnessInputMessage::emit(Event::UiPromptSubmitted(
        tau_proto::UiPromptSubmitted {
            response_schema: None,
            delivery_delay: None,
            literal: false,
            session_id: SESSION.parse()?,
            agent_id: AGENT.parse()?,
            text: "seed".to_owned(),
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: Some("seed".to_owned()),
        },
    )))?;
    wait_for_idle(&mut ui, AGENT)?;
    let output = cli(&fixture)
        .args([
            "message",
            &format!("{SESSION}/missing-agent"),
            "not delivered",
        ])
        .output()?;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("message rejected"));

    let mut child = cli(&fixture)
        .args(["message", &format!("&{SESSION}")])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(INPUT.as_bytes())?;
    let output = child.wait_with_output()?;
    assert!(
        output.status.success(),
        "{:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "message delivered\n"
    );
    wait_for_idle(&mut ui, AGENT)?;
    let output = cli(&fixture)
        .args(["message", "--wait-response", AGENT, "question"])
        .output()?;
    assert!(
        output.status.success(),
        "{:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, RESPONSE.as_bytes());
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "message delivered\n"
    );
    wait_for_idle(&mut ui, AGENT)?;
    let schema = fixture.config_dir().join("reply schema.json");
    std::fs::write(&schema, "null")?;
    for flags in [&[][..], &["--wait-response"][..]] {
        let output = cli(&fixture)
            .arg("message")
            .args(flags)
            .arg("--require-response-schema")
            .arg(&schema)
            .args([AGENT, "count"])
            .output()?;
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let expected = if flags.is_empty() {
            "--wait-response"
        } else {
            "invalid response schema"
        };
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(expected),
            "{output:?}"
        );
    }
    std::fs::write(&schema, r#"{ "type": "integer" }"#)?;
    let output = cli(&fixture)
        .args(["message", "--wait-response", "--require-response-schema"])
        .arg(&schema)
        .args([AGENT, "count"])
        .output()?;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b" 42\n");
    wait_for_idle(&mut ui, AGENT)?;

    // The fake provider first returns ordinary assistant text. Only the
    // distinct tool reply issued after the reminder may appear on stdout.
    let waiting = cli(&fixture)
        .args([
            "message",
            "--wait-response",
            "--timeout",
            "5s",
            AGENT,
            "reply after reminder",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let output = wait_for_deadline_exit(waiting)?;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"explicit tool reply\n");
    wait_for_idle(&mut ui, AGENT)?;

    // Like exec, a caller deadline also applies while stdin is still open.
    let mut waiting = cli(&fixture)
        .args(["message", "--wait-response", "--timeout", "100ms", AGENT])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let open_stdin = waiting.stdin.take().expect("stdin");
    let output = wait_for_deadline_exit(waiting)?;
    drop(open_stdin);
    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("timed out before sending message"),
        "{output:?}"
    );

    // ACK confirms receipt, not the timing of inference or reminder
    // publication. The timeout scenario accepts an expired reminder or none.
    let waiting = cli(&fixture)
        .args([
            "message",
            "--wait-response",
            "--timeout",
            "2s",
            "--require-response-schema",
        ])
        .arg(&schema)
        .args([AGENT, "no JSON reply"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let output = wait_for_deadline_exit(waiting)?;
    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.starts_with("message delivered\n"), "{output:?}");
    assert!(
        stderr.contains("timed out waiting for final response"),
        "{output:?}"
    );
    wait_for_idle(&mut ui, AGENT)?;

    let mut waiting = cli(&fixture)
        .args([
            "message",
            "--wait-response",
            &format!("&{SESSION}/@{AGENT}"),
            "no tool response",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stderr = waiting.stderr.take().expect("stderr");
    let (ack_tx, ack_rx) = mpsc::channel();
    let ack_reader = std::thread::spawn(move || {
        let mut line = String::new();
        let result = BufReader::new(stderr).read_line(&mut line).map(|_| line);
        let _ = ack_tx.send(result);
    });
    let ack = ack_rx.recv_timeout(Duration::from_secs(5));
    if ack.is_err() {
        waiting.kill()?;
        waiting.wait()?;
    }
    ack_reader.join().expect("ACK reader");
    assert_eq!(ack??, "message delivered\n");
    wait_for_idle(&mut ui, AGENT)?;
    assert!(
        waiting.try_wait()?.is_none(),
        "the caller must still be waiting before SIGINT"
    );
    kill(Pid::from_raw(waiting.id().try_into()?), Signal::SIGINT)?;
    let output = waiting.wait_with_output()?;
    use std::os::unix::process::ExitStatusExt as _;
    assert_eq!(output.status.signal(), Some(nix::libc::SIGINT));
    assert!(output.stdout.is_empty());
    ui.send(&HarnessInputMessage::UiShutdownRequest(
        tau_proto::UiShutdownRequest {},
    ))?;
    drop(ui);
    daemon.finish()?;
    fixture.assert_consumed()?;
    Ok(())
}

/// A deadline regression must not strand a caller that will never get a reply.
fn wait_for_deadline_exit(mut child: Child) -> Result<Output, Box<dyn std::error::Error>> {
    let readiness = open_pidfd(child.id()).and_then(|pidfd| {
        let mut fds = [PollFd::new(pidfd.as_fd(), PollFlags::POLLIN)];
        poll(&mut fds, 8_000u16).map_err(io::Error::from)
    });
    if !matches!(readiness, Ok(1)) {
        let _ = child.kill();
        child.wait()?;
        readiness?;
        return Err("CLI outlived its independent test watchdog".into());
    }
    Ok(child.wait_with_output()?)
}

/// Serialize requests behind a completed provider turn, not an arbitrary sleep.
fn wait_for_idle(peer: &mut SocketPeer, agent: &str) -> Result<(), Box<dyn std::error::Error>> {
    let mut finished = false;
    loop {
        match recv_event(peer)? {
            Event::ProviderResponseFinished(event)
                if event.agent_id.as_str() == agent
                    && event.stop_reason == tau_proto::ProviderStopReason::EndTurn
                    && event.final_status_disposition
                        == tau_proto::FinalStatusDisposition::Accepted =>
            {
                finished = true
            }
            Event::AgentStatsUpdated(stats)
                if finished
                    && stats.agent_id.as_str() == agent
                    && stats.runtime_state == AgentRuntimeState::Idle
                    && stats.tools.in_flight == 0 =>
            {
                return Ok(());
            }
            _ => {}
        }
    }
}
