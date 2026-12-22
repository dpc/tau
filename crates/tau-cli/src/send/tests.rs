use std::io::{BufWriter, Cursor, Read, Write};
use std::net::Shutdown;
use std::os::unix::net as path_std_os_unix_net;
use std::sync::mpsc;
use std::time as path_std_time;

use tau_proto::{
    Event, EventDelivery, HarnessInputMessage, HarnessOutputMessage, NodeId, PromptOriginator,
    SessionAccepted, UiCreateAgent, UiCreateAgentInitialPrompt, UiCreateAgentOutcome,
    UiCreateAgentRejection, UiCreateAgentResult, UiRoleUpdateAction, UiTreeNavigationTarget,
};

use super::{
    command_response_stdout_text, event_for_test_line, message_for_line, read_command_response,
    run_send as run_send_typed,
};
use crate::chat::extension_command;
use crate::test_support::TREE_PREVIEW_PARITY_NOTICE;

const SESSION_ID: &str = "test-session";

fn with_prompt_peer(
    timeout: path_std_time::Duration,
    respond: impl FnOnce(
        &mut tau_proto::HarnessOutputWriter<path_std_os_unix_net::UnixStream>,
        UiCreateAgent,
    ) + Send
    + 'static,
) -> Result<(), crate::CliError> {
    with_peer(timeout, Some("reviewer"), None, move |input, output| {
        let Some(HarnessInputMessage::Emit(emit)) = input.read_message().expect("submission")
        else {
            panic!("expected prompt submission without subscribing");
        };
        let Event::UiCreateAgent(request) = *emit.event else {
            panic!("expected create-agent prompt");
        };
        assert_eq!(request.role, "reviewer");
        assert_eq!(
            request.initial_prompt.as_deref(),
            Some("normal user message")
        );
        respond(output, request);
    })
}

fn with_peer(
    timeout: path_std_time::Duration,
    role: Option<&str>,
    version: Option<tau_proto::ProtocolVersion>,
    respond: impl FnOnce(
        &mut tau_proto::HarnessInputReader<path_std_os_unix_net::UnixStream>,
        &mut tau_proto::HarnessOutputWriter<path_std_os_unix_net::UnixStream>,
    ) + Send
    + 'static,
) -> Result<(), crate::CliError> {
    with_socket(version, respond, |socket, session_id| {
        super::send_prompt(
            socket,
            session_id,
            role,
            "normal user message".to_owned(),
            super::PromptCommandHandling::Interpret,
            path_std_time::Instant::now() + timeout,
        )
    })
}

fn with_socket(
    version: Option<tau_proto::ProtocolVersion>,
    respond: impl FnOnce(
        &mut tau_proto::HarnessInputReader<path_std_os_unix_net::UnixStream>,
        &mut tau_proto::HarnessOutputWriter<path_std_os_unix_net::UnixStream>,
    ) + Send
    + 'static,
    send: impl FnOnce(&std::path::Path, &tau_proto::SessionId) -> Result<(), crate::CliError>,
) -> Result<(), crate::CliError> {
    let directory = tempfile::tempdir().expect("socket directory");
    let socket = directory.path().join("harness.sock");
    let listener = path_std_os_unix_net::UnixListener::bind(&socket).expect("listen");
    let session_id = SESSION_ID.parse().expect("session");
    let peer = std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept");
        stream
            .set_read_timeout(Some(path_std_time::Duration::from_secs(4)))
            .expect("peer timeout");
        let mut input = tau_proto::HarnessInputReader::new(stream.try_clone().expect("clone"));
        let mut output = tau_proto::HarnessOutputWriter::new(stream);
        let Some(HarnessInputMessage::Hello(hello)) = input.read_message().expect("hello") else {
            panic!("expected UI hello");
        };
        assert_eq!(
            hello
                .expected_session_id
                .as_ref()
                .map(tau_proto::SessionId::as_str),
            Some(SESSION_ID)
        );
        output
            .write_message(&HarnessOutputMessage::SessionAccepted(SessionAccepted {
                session_id: SESSION_ID.parse().expect("session"),
                harness_protocol_version: version,
            }))
            .expect("admit");
        output.flush().expect("flush");
        respond(&mut input, &mut output);
        assert!(input.read_message().expect("client detached").is_none());
        listener
    });
    let result = send(&socket, &session_id);
    let listener = peer.join().expect("peer");
    listener.set_nonblocking(true).expect("nonblocking");
    assert_eq!(
        listener.accept().expect_err("no reconnection").kind(),
        std::io::ErrorKind::WouldBlock
    );
    result
}

#[test]
fn headless_main_prompt_requires_confirmation_support_before_sending() {
    let error = with_peer(
        path_std_time::Duration::from_secs(3),
        None,
        Some(tau_proto::ProtocolVersion::new(30, 0)),
        |_, _| {},
    )
    .expect_err("old daemon");
    assert!(error.to_string().contains("30.1"));
}

#[test]
fn headless_main_prompt_waits_for_direct_correlated_admission() {
    for scenario in [
        "accepted",
        "rejected",
        "mainless",
        "unavailable",
        "wrong correlation",
    ] {
        let result = with_peer(
            path_std_time::Duration::from_secs(3),
            None,
            Some(tau_proto::PROTOCOL_VERSION),
            move |input, output| {
                assert!(matches!(
                    input.read_message().expect("ensure main"),
                    Some(HarnessInputMessage::UiEnsureMainAgent)
                ));
                let (session_id, main) = replay_main(input, output, scenario);
                if matches!(scenario, "mainless" | "unavailable") {
                    return;
                }
                let Some(HarnessInputMessage::Emit(emit)) = input.read_message().expect("prompt")
                else {
                    panic!("expected prompt")
                };
                let Event::UiPromptSubmitted(request) = *emit.event else {
                    panic!("expected existing-agent prompt")
                };
                assert_eq!(request.agent_id, main);
                assert_eq!(request.session_id, session_id);
                assert_eq!(request.text, "normal user message");
                let (kind, message) = match scenario {
                    "accepted" => (
                        tau_proto::notice_kind::UI_PROMPT_ACCEPTED,
                        request.ctx_id.expect("correlation"),
                    ),
                    "rejected" => (
                        tau_proto::notice_kind::UI_COMMAND_ERROR,
                        "not admitted".to_owned(),
                    ),
                    _ => (
                        tau_proto::notice_kind::UI_PROMPT_ACCEPTED,
                        "other".to_owned(),
                    ),
                };
                output
                    .write_message(&HarnessOutputMessage::deliver(Event::HarnessNotice(
                        tau_proto::HarnessNotice::response(
                            kind,
                            message,
                            tau_proto::NoticeLevel::Info,
                        ),
                    )))
                    .expect("response");
                output.flush().expect("flush response");
                if scenario == "wrong correlation" {
                    output.get_ref().shutdown(Shutdown::Write).expect("EOF");
                }
            },
        );
        let expected = match scenario {
            "accepted" => {
                result.expect("accepted");
                continue;
            }
            "rejected" => "not admitted",
            "mainless" => "no main agent",
            "unavailable" => "unavailable",
            _ => "acceptance unconfirmed",
        };
        let error = result.expect_err(scenario);
        assert!(error.to_string().contains(expected), "{error}");
    }
}

fn replay_main(
    input: &mut tau_proto::HarnessInputReader<path_std_os_unix_net::UnixStream>,
    output: &mut tau_proto::HarnessOutputWriter<path_std_os_unix_net::UnixStream>,
    scenario: &str,
) -> (tau_proto::SessionId, tau_proto::AgentId) {
    let Some(HarnessInputMessage::Subscribe(subscription)) =
        input.read_message().expect("subscription")
    else {
        panic!("expected only subscription")
    };
    assert!(subscription.historical_selectors.is_empty());
    assert!(subscription.live_selectors.is_empty());
    let session_id = SESSION_ID.parse::<tau_proto::SessionId>().expect("session");
    let main = "coordinator-Bgaa"
        .parse::<tau_proto::AgentId>()
        .expect("agent");
    output
        .write_message(&HarnessOutputMessage::deliver(Event::SessionAgentLoaded(
            tau_proto::SessionAgentLoaded {
                main: false,
                session_id: session_id.clone(),
                agent_id: "worker-Bgab".parse().expect("worker"),
                agent_initialization_id: "init".parse().expect("initialization"),
                ephemeral: false,
            },
        )))
        .expect("worker");
    if scenario == "unavailable" {
        output
            .write_message(&HarnessOutputMessage::deliver(
                Event::AgentRuntimeUnavailable(tau_proto::AgentRuntimeUnavailable {
                    session_id: session_id.clone(),
                    agent_id: main.clone(),
                }),
            ))
            .expect("unavailable");
    }
    output
        .write_message(&HarnessOutputMessage::deliver(
            Event::SessionReplayComplete(tau_proto::SessionReplayComplete {
                session_id: session_id.clone(),
                main_agent_id: (scenario != "mainless").then_some(main.clone()),
                error: None,
            }),
        ))
        .expect("replay boundary");
    output.flush().expect("flush replay");
    (session_id, main)
}

fn with_command(
    line: &str,
    respond: impl FnOnce(
        &mut tau_proto::HarnessInputReader<path_std_os_unix_net::UnixStream>,
        &mut tau_proto::HarnessOutputWriter<path_std_os_unix_net::UnixStream>,
    ) + Send
    + 'static,
) -> Result<(), crate::CliError> {
    with_socket(
        Some(tau_proto::PROTOCOL_VERSION),
        respond,
        |socket, session_id| {
            super::send_message_to_socket(
                socket,
                session_id,
                message(line).expect("command"),
                path_std_time::Duration::from_secs(3),
            )
        },
    )
}

#[test]
fn headless_controls_require_an_existing_available_main() {
    for scenario in ["mainless", "unavailable"] {
        for line in [":tree", ":tree root", ":cancel", ":retry"] {
            let error = with_command(line, move |input, output| {
                replay_main(input, output, scenario);
            })
            .expect_err("no usable main");
            assert!(error.to_string().contains("attach and select"), "{error}");
        }
    }
}

fn notice(kind: &str) -> HarnessOutputMessage {
    HarnessOutputMessage::deliver(Event::HarnessNotice(tau_proto::HarnessNotice::response(
        kind,
        "control result",
        tau_proto::NoticeLevel::Info,
    )))
}

#[test]
fn headless_controls_wait_for_directed_results() {
    for line in [
        ":tree",
        ":tree root",
        ":cancel",
        ":model test/model",
        ":effort reset",
        ":compact",
    ] {
        for accepted in [false, true] {
            let result = with_command(line, move |input, output| {
                let expected = matches!(line, ":tree" | ":tree root" | ":cancel")
                    .then(|| replay_main(input, output, "available").1);
                let target = match input.read_message().expect("command").expect("sent") {
                    HarnessInputMessage::UiTreeRequest(req) => req.target_agent_id,
                    HarnessInputMessage::Emit(emit) => match *emit.event {
                        Event::UiNavigateTree(req) => req.target_agent_id,
                        Event::UiCancelPrompt(req) => req.target_agent_id,
                        Event::UiAgentModelSelect(req) => req.target_agent_id,
                        Event::UiAgentEffortSelect(req) => req.target_agent_id,
                        Event::UiCompactRequest(req) => req.target_agent_id,
                        other => panic!("unexpected {other:?}"),
                    },
                    other => panic!("unexpected {other:?}"),
                };
                assert_eq!(target, expected);
                output
                    .write_message(&notice(if accepted {
                        tau_proto::notice_kind::HARNESS_NOTICE
                    } else {
                        tau_proto::notice_kind::UI_COMMAND_ERROR
                    }))
                    .expect("response");
                output.flush().expect("flush");
            });
            if accepted {
                result.expect("confirmed");
            } else {
                let error = result.expect_err(line).to_string();
                assert!(error.contains("control result"), "{error}");
                if line == ":compact" {
                    assert!(error.contains("attach and select"));
                }
            }
        }
    }
}

#[test]
fn headless_retry_requires_matching_typed_acceptance() {
    use tau_proto::RetryPromptStatus::{Accepted, NotParked};
    for status in [None, Some(NotParked), Some(Accepted)] {
        let result = with_command(":retry", move |input, output| {
            let (_, main) = replay_main(input, output, "available");
            let Some(HarnessInputMessage::Emit(emit)) = input.read_message().expect("command")
            else {
                panic!("expected event")
            };
            let Event::UiRetryPrompt(req) = *emit.event else {
                panic!("expected retry")
            };
            assert_eq!(req.target_agent_id.as_ref(), Some(&main));
            output
                .write_message(&notice(tau_proto::notice_kind::HARNESS_NOTICE))
                .expect("other notice");
            for (request_id, status) in [
                (
                    tau_proto::RetryPromptRequestId::parse("0000000000000000")
                        .expect("other request"),
                    Some(Accepted),
                ),
                (req.request_id, status),
            ] {
                output
                    .write_message(&HarnessOutputMessage::deliver(Event::UiRetryPromptResult(
                        tau_proto::UiRetryPromptResult {
                            request_id,
                            target_agent_id: Some(main.clone()),
                            target_label: "main".to_owned(),
                            status,
                            message: "retry result".to_owned(),
                        },
                    )))
                    .expect("response");
            }
            output.flush().expect("flush");
        });
        if status == Some(Accepted) {
            result.expect("accepted");
        } else {
            assert!(
                result
                    .expect_err("rejection")
                    .to_string()
                    .contains("retry result")
            );
        }
    }
}

fn prompt_result(request: UiCreateAgent, outcome: UiCreateAgentOutcome) -> HarnessOutputMessage {
    HarnessOutputMessage::Deliver(EventDelivery::direct(Event::UiCreateAgentResult(
        UiCreateAgentResult {
            request_id: request.request_id,
            session_id: request.session_id,
            outcome,
        },
    )))
}

fn created(initial_prompt: UiCreateAgentInitialPrompt) -> UiCreateAgentOutcome {
    UiCreateAgentOutcome::Created {
        agent_id: "test-agent".parse().expect("agent"),
        initial_prompt,
    }
}

#[test]
fn headless_prompt_ignores_unrelated_results_and_detaches_at_acceptance() {
    with_prompt_peer(path_std_time::Duration::from_secs(3), |output, request| {
        let rejected = UiCreateAgentOutcome::Rejected {
            reason: UiCreateAgentRejection::RoleUnavailable,
            message: "unrelated rejection".to_owned(),
            agent_id: None,
        };
        let mut wrong_request = request.clone();
        wrong_request.request_id = "other-request".to_owned();
        let mut wrong_session = request.clone();
        wrong_session.session_id = "other-session".parse().expect("session");
        for frame in [
            HarnessOutputMessage::Deliver(EventDelivery::direct(Event::HarnessNotice(
                tau_proto::HarnessNotice {
                    kind: tau_proto::notice_kind::HARNESS_NOTICE.to_owned(),
                    message: "unrelated command response".to_owned(),
                    level: tau_proto::NoticeLevel::Info,
                    purpose: tau_proto::NoticePurpose::Response,
                },
            ))),
            prompt_result(wrong_request, rejected.clone()),
            prompt_result(wrong_session, rejected),
            prompt_result(request, created(UiCreateAgentInitialPrompt::Queued)),
        ] {
            output.write_message(&frame).expect("frame");
        }
        output.flush().expect("flush");
        // The fixture waits for the client to detach without sending any
        // inference events or closing its write side.
    })
    .expect("matching acceptance");
}

#[test]
fn headless_prompt_requires_the_initial_prompt_to_be_queued() {
    for (outcome, expected) in [
        (
            created(UiCreateAgentInitialPrompt::Absent),
            "without queuing",
        ),
        (
            UiCreateAgentOutcome::Rejected {
                reason: UiCreateAgentRejection::InitialPromptFailed,
                message: "could not admit the initial prompt".to_owned(),
                agent_id: Some("test-agent".parse().expect("agent")),
            },
            "prompt rejected: could not admit the initial prompt",
        ),
    ] {
        let error = with_prompt_peer(
            path_std_time::Duration::from_secs(3),
            move |output, request| {
                output
                    .write_message(&prompt_result(request, outcome))
                    .expect("result");
                output.flush().expect("flush");
            },
        )
        .expect_err("prompt was not queued");
        assert!(error.to_string().contains(expected), "{error}");
    }
}

#[test]
fn headless_prompt_transport_failures_leave_acceptance_unconfirmed() {
    const MALFORMED: &[u8] = &[0xff];
    let decode_failure = tau_proto::decode_harness_output_from_slice(MALFORMED)
        .expect_err("invalid CBOR")
        .to_string();
    for (response, expected) in [
        ("eof", "daemon disconnected"),
        ("disconnect", "connection closed by test peer"),
        ("malformed", decode_failure.as_str()),
        ("no reply", "deadline elapsed"),
    ] {
        let error = with_prompt_peer(path_std_time::Duration::from_secs(1), move |output, _| {
            match response {
                "eof" => output.get_ref().shutdown(Shutdown::Write).expect("EOF"),
                "disconnect" => {
                    output
                        .write_message(&HarnessOutputMessage::Disconnect(tau_proto::Disconnect {
                            reason: Some("connection closed by test peer".to_owned()),
                        }))
                        .expect("disconnect");
                }
                "malformed" => output.get_ref().write_all(MALFORMED).expect("invalid CBOR"),
                "no reply" => {}
                _ => unreachable!(),
            }
            output.flush().expect("flush");
        })
        .expect_err(response);
        let message = error.to_string();
        assert!(
            message.contains("prompt acceptance unconfirmed"),
            "{response}: {message}"
        );
        assert!(message.contains(expected), "{response}: {message}");
        assert!(
            message.contains("submission was not retried"),
            "{response}: {message}"
        );
    }
}

struct LateReplyTail {
    /// Remaining bytes of a valid matching result.
    bytes: Cursor<Vec<u8>>,
    /// Withhold those bytes until the submission deadline has expired.
    deadline: path_std_time::Instant,
    /// Lets the test distinguish completing the read from skipping it.
    read: mpsc::Sender<usize>,
}

impl Read for LateReplyTail {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        while let Some(remaining) = self
            .deadline
            .checked_duration_since(path_std_time::Instant::now())
        {
            std::thread::sleep(remaining);
        }
        let bytes = self.bytes.read(buffer)?;
        self.read.send(bytes).expect("read observer");
        Ok(bytes)
    }
}

#[test]
fn headless_prompt_rejects_a_matching_reply_that_finishes_decoding_after_deadline() {
    let session_id = SESSION_ID.parse::<tau_proto::SessionId>().expect("session");
    let Some(Event::UiCreateAgent(request)) = event("normal user message") else {
        panic!("expected prompt");
    };
    let request_id = request.request_id.clone();
    let mut bytes = Vec::new();
    let mut output = tau_proto::HarnessOutputWriter::new(&mut bytes);
    output
        .write_message(&prompt_result(
            request,
            created(UiCreateAgentInitialPrompt::Queued),
        ))
        .expect("result");
    let tail = bytes.split_off(bytes.len() / 2);
    let tail_len = tail.len();
    let (read, observed) = mpsc::channel();
    let deadline = path_std_time::Instant::now() + path_std_time::Duration::from_secs(1);
    let source = Cursor::new(bytes).chain(LateReplyTail {
        bytes: Cursor::new(tail),
        deadline,
        read,
    });
    let mut reader = tau_proto::PeerInputReader::new(Box::new(source) as Box<dyn Read + Send>);
    let error = super::read_prompt_acceptance(
        &mut reader,
        &session_id,
        super::Admission::Create(request_id),
        deadline,
    )
    .expect_err("expired deadline");
    assert_eq!(
        observed.try_recv().expect("read completed across deadline"),
        tail_len
    );
    assert!(
        error
            .to_string()
            .contains("acceptance unconfirmed: deadline elapsed")
    );
}

/// Headless execution subscribes before discovery, targets the advertised
/// nonce, sends exactly once, and returns only after authenticated acceptance.
#[test]
fn headless_shell_socket_discovers_submits_once_and_waits_for_acceptance() {
    use tau_shell_interaction::{Operation, Reply, Response, Target};
    let session = SESSION_ID.parse().expect("session");
    let (client, server) = path_std_os_unix_net::UnixStream::pair().expect("socket pair");
    client
        .set_read_timeout(Some(path_std_time::Duration::from_secs(3)))
        .expect("timeout");
    server
        .set_read_timeout(Some(path_std_time::Duration::from_secs(3)))
        .expect("timeout");
    let mut reader = tau_proto::PeerInputReader::new(
        Box::new(client.try_clone().expect("clone")) as Box<dyn std::io::Read + Send>
    );
    let mut writer = tau_proto::PeerOutputWriter::new(BufWriter::new(
        Box::new(client) as Box<dyn std::io::Write + Send>
    ));
    let peer = std::thread::spawn(move || {
        let mut input = tau_proto::HarnessInputReader::new(server.try_clone().expect("clone"));
        let mut output = tau_proto::HarnessOutputWriter::new(server);
        assert!(matches!(
            input.read_message().expect("subscribe"),
            Some(HarnessInputMessage::Subscribe(_))
        ));
        let read_request =
            |input: &mut tau_proto::HarnessInputReader<path_std_os_unix_net::UnixStream>| {
                let Some(HarnessInputMessage::Emit(emit)) = input.read_message().expect("request")
                else {
                    panic!("emit")
                };
                tau_shell_interaction::decode_request(&emit.event).expect("endpoint request")
            };
        let discover = read_request(&mut input);
        assert!(matches!(discover.operation, Operation::Discover));
        let target = Target {
            instance: "remote".parse().expect("instance"),
            nonce: tau_shell_interaction::nonce(),
        };
        let publish =
            |output: &mut tau_proto::HarnessOutputWriter<path_std_os_unix_net::UnixStream>,
             reply: Reply| {
                let HarnessInputMessage::Emit(emit) = tau_shell_interaction::reply_message(&reply)
                else {
                    unreachable!()
                };
                let mut delivery =
                    tau_proto::EventDelivery::live(tau_proto::UnixMicros::now(), *emit.event);
                delivery.publisher = Some(tau_proto::EventPublisher::Extension {
                    name: reply.target.instance.clone(),
                    instance_id: tau_proto::ExtensionInstanceId::new(1),
                    connection_id: "remote-connection".parse().expect("connection"),
                });
                output
                    .write_message(&HarnessOutputMessage::Deliver(delivery))
                    .expect("reply");
                output.flush().expect("flush");
            };
        publish(
            &mut output,
            Reply {
                context: discover.context,
                target: target.clone(),
                response: Response::Available {
                    execute: true,
                    complete: true,
                },
            },
        );
        assert!(matches!(
            read_request(&mut input).operation,
            Operation::Running
        ));
        let execute = read_request(&mut input);
        assert_eq!(execute.target.as_ref(), Some(&target));
        assert_eq!(execute.context.agent_id, None);
        assert!(
            matches!(&execute.operation, Operation::Execute { command, include_in_context: false } if command == "printf 'hé llo'")
        );
        let started = tau_proto::UiShellCommand {
            session_id: execute.context.session_id.clone(),
            command_id: execute.context.request_id.parse().expect("command ID"),
            command: "printf 'hé llo'".to_owned(),
            include_in_context: false,
            target_agent_id: None,
        };
        publish(
            &mut output,
            Reply {
                context: execute.context,
                target,
                response: Response::Started(tau_shell_interaction::RunningCommand {
                    owner: "headless-ui".parse().expect("owner"),
                    command: started,
                }),
            },
        );
        assert!(
            input.read_message().expect("client detached").is_none(),
            "no execution retry"
        );
    });
    super::send_shell_connected(
        &session,
        "!remote printf 'hé llo'",
        &"remote".parse().expect("instance"),
        &mut reader,
        &mut writer,
        path_std_time::Instant::now() + path_std_time::Duration::from_secs(3),
    )
    .expect("accepted");
    drop(reader);
    drop(writer);
    peer.join().expect("peer");
}

/// A spent absolute deadline cannot be extended by buffered irrelevant frames.
#[test]
fn headless_shell_deadline_never_retries_execution() {
    let mut reader = tau_proto::PeerInputReader::new(
        Box::new(std::io::empty()) as Box<dyn std::io::Read + Send>
    );
    let mut writer = tau_proto::PeerOutputWriter::new(BufWriter::new(
        Box::new(std::io::sink()) as Box<dyn std::io::Write + Send>
    ));
    let error = super::send_shell_connected(
        &SESSION_ID.parse().expect("session"),
        "!remote pwd",
        &"remote".parse().expect("instance"),
        &mut reader,
        &mut writer,
        path_std_time::Instant::now(),
    )
    .expect_err("expired");
    assert!(
        error
            .to_string()
            .contains("discovery failed before submission")
    );
    assert!(error.to_string().contains("execution was not retried"));
}

fn event(text: &str) -> Option<Event> {
    event_for_test_line(SESSION_ID, text)
}

fn message(text: &str) -> Option<HarnessInputMessage> {
    message_for_line(SESSION_ID, text)
}

fn run_send(session_id: &str, line: &str) -> Result<(), crate::CliError> {
    run_send_typed(
        &session_id.parse().expect("test session id must be valid"),
        line,
        None,
    )
}

fn prompt_text(text: &str) -> String {
    match event(text).expect("prompt event") {
        Event::UiCreateAgent(req) => {
            assert_eq!(req.session_id, SESSION_ID);
            assert_eq!(req.role, "reviewer");
            assert_eq!(req.model_override, None);
            assert_eq!(req.originator, PromptOriginator::User);
            let ctx_id = req.ctx_id.as_deref().expect("prompt correlation id");
            assert!(!ctx_id.is_empty());
            assert_ne!(ctx_id, req.request_id);
            req.initial_prompt.expect("initial prompt")
        }
        other => panic!("expected UiCreateAgent, got {other:?}"),
    }
}

/// Headless send intentionally treats interactive-only exit commands as
/// no-ops.
#[test]
fn quit_session_and_detach_are_no_ops() {
    assert_eq!(event(":quit"), None);
    assert_eq!(event(":quit-session"), None);
    assert_eq!(event(":detach"), None);
}

/// Headless send accepts only exact, supported UI actions as no-ops.
#[test]
fn binding_commands_are_exact_headless_no_ops() {
    for command in [
        ":action agent-pick",
        ":action agent-pick-all",
        ":action verbose-mode-toggle",
    ] {
        run_send("definitely-not-running", command).expect("exact binding action must be a no-op");
    }
    for command in [
        ":action",
        ":action agent-pick unexpected",
        ":action unknown",
        ":pick-agent",
        ":pick-agent-all",
        ":verbose-mode-toggle",
    ] {
        let error = run_send("definitely-not-running", command)
            .expect_err("invalid action must fail before daemon lookup");
        assert!(error.to_string().contains("unknown or unsupported command"));
    }
}

/// `:session-stats` is interactive-only, so headless send accepts its exact
/// form without daemon contact while rejecting accidental arguments.
#[test]
fn session_stats_is_an_exact_headless_no_op() {
    run_send("definitely-not-running", ":session-stats")
        .expect("exact session stats command must be a no-op");
    let error = run_send("definitely-not-running", ":session-stats unexpected")
        .expect_err("session stats arguments must fail before daemon lookup");
    assert!(error.to_string().contains("unknown or unsupported command"));
}

/// Provider usage depends on interactive renderer observations.
#[test]
fn provider_usage_is_an_exact_headless_no_op() {
    run_send("definitely-not-running", ":provider usage")
        .expect("exact provider usage command must be a no-op");
    let error = run_send("definitely-not-running", ":provider usage unexpected")
        .expect_err("provider usage arguments must fail before daemon lookup");
    assert!(error.to_string().contains("unknown or unsupported command"));
}

/// `:cancel` maps to the broadcast cancel form; the harness may later
/// retarget it.
#[test]
fn cancel_requests_prompt_cancellation() {
    match event(":cancel").expect("cancel event") {
        Event::UiCancelPrompt(cancel) => {
            assert_eq!(cancel.session_id, SESSION_ID);
            assert_eq!(cancel.agent_prompt_id, None);
        }
        other => panic!("expected UiCancelPrompt, got {other:?}"),
    }
}

/// Headless send must provide the same exact logical-retry control as the
/// interactive static command rather than submitting prompt text.
#[test]
fn retry_requests_exact_delayed_prompt_release() {
    match event(":retry").expect("retry event") {
        Event::UiRetryPrompt(retry) => {
            assert_eq!(retry.session_id, SESSION_ID);
            assert_eq!(retry.target_agent_id, None);
            assert_eq!(retry.agent_prompt_id, None);
        }
        other => panic!("expected UiRetryPrompt, got {other:?}"),
    }
    assert!(
        !matches!(event(":retry later"), Some(Event::UiRetryPrompt(_))),
        "arguments must not invoke retry"
    );
    assert!(matches!(event(":retry "), Some(Event::UiRetryPrompt(_))));
    for malformed in [":retry\tlater", ":retry\nlater"] {
        assert_eq!(
            event(malformed),
            None,
            "malformed retry syntax must neither retry nor become a prompt"
        );
    }
}

/// Headless send shares the named restart and bare recovery
/// command grammar instead of converting it into prompt text.
#[test]
fn extension_restart_builds_dedicated_requests() {
    for (line, expected) in [
        (":extension restart", None),
        (
            ":extension restart tool-a",
            Some(tau_proto::ExtensionName::parse("tool-a").expect("valid extension name")),
        ),
    ] {
        let HarnessInputMessage::UiRetryExtensionRequest(request) =
            message(line).expect("retry extension message")
        else {
            panic!("expected dedicated retry extension request");
        };
        assert_eq!(request.extension_name, expected);
        assert_eq!(request.restart_running, expected.is_some());
    }
    for retired in [":retry-extension", ":retry-extension vm"] {
        let error = run_send("definitely-not-running", retired).expect_err("retired command");
        assert!(error.to_string().contains("unknown or unsupported command"));
    }
}

/// The overview is version-gated; named stats use the same request from either
/// namespace and keep working against older harnesses.
#[test]
fn extension_namespace_routes_local_controls() {
    let named = message(":debug extension-event-stats vm").expect("named stats message");
    assert_eq!(message(":extension stats vm"), Some(named.clone()));
    assert!(extension_command::support_error(&named, None).is_none());
    let overview = message(":extension stats").expect("overview message");
    assert!(
        matches!(&overview, HarnessInputMessage::UiDebugEventStatsRequest(req) if req.extension_name.is_none())
    );
    assert!(
        extension_command::support_error(&overview, Some(tau_proto::ProtocolVersion::new(29, 3)))
            .is_some()
    );
    assert!(
        extension_command::support_error(&overview, Some(tau_proto::PROTOCOL_VERSION)).is_none()
    );
    for invalid in [
        ":extension",
        ":extension restart bad/name",
        ":extension restart a b",
        ":extension stats a b",
        ":extension unknown",
    ] {
        let error =
            run_send("definitely-not-running", invalid).expect_err("invalid extension command");
        assert!(
            error.to_string().contains("usage: :extension"),
            "{invalid}: {error}"
        );
    }
}

/// A one-shot UI has no useful counters of its own; invalid debug invocations
/// and retired spellings fail locally before looking up a daemon.
#[test]
fn debug_commands_validate_headless_usage() {
    run_send("definitely-not-running", ":debug ui-event-stats")
        .expect("the UI-local command must be a no-op");
    for invalid in [
        ":debug",
        ":debug unknown",
        ":debug ui-event-stats extra",
        ":debug extension-event-stats",
        ":debug extension-event-stats std-shell extra",
    ] {
        let error = run_send("definitely-not-running", invalid).expect_err("invalid debug command");
        assert!(
            error.to_string().contains("usage: :debug"),
            "{invalid}: {error}"
        );
    }
    for retired in [
        ":debug-show-ui-event-stats",
        ":debug-show-event-stats std-shell",
    ] {
        let error = run_send("definitely-not-running", retired).expect_err("retired command");
        assert!(
            error.to_string().contains("unknown or unsupported command"),
            "{retired}: {error}"
        );
    }
}

/// Tree commands are daemon-side operations, while malformed navigation
/// stays a prompt.
#[test]
fn tree_commands_request_or_navigate_tree() {
    match message(":tree").expect("tree message") {
        HarnessInputMessage::UiTreeRequest(req) => assert_eq!(req.session_id, SESSION_ID),
        other => panic!("expected UiTreeRequest message, got {other:?}"),
    }

    match event(":tree 42").expect("navigate event") {
        Event::UiNavigateTree(req) => {
            assert_eq!(req.session_id, SESSION_ID);
            assert_eq!(req.target, UiTreeNavigationTarget::PromptAnchor(42));
        }
        other => panic!("expected UiNavigateTree, got {other:?}"),
    }

    match event(":tree 0").expect("root navigate event") {
        Event::UiNavigateTree(req) => {
            assert_eq!(req.session_id, SESSION_ID);
            assert_eq!(req.target, UiTreeNavigationTarget::Root);
        }
        other => panic!("expected UiNavigateTree, got {other:?}"),
    }

    match event(":tree node 42").expect("raw node navigate event") {
        Event::UiNavigateTree(req) => {
            assert_eq!(req.session_id, SESSION_ID);
            assert_eq!(req.target, UiTreeNavigationTarget::Node(NodeId::new(42)));
        }
        other => panic!("expected UiNavigateTree, got {other:?}"),
    }

    assert_eq!(event(":tree nope"), None);
}

/// The one-shot headless tree client consumes the same single multiline notice
/// sent to interactive UIs.
#[test]
fn headless_tree_result_reads_one_multiline_notice() {
    let (reader_stream, mut harness_stream) =
        path_std_os_unix_net::UnixStream::pair().expect("reader stream pair");
    reader_stream
        .set_read_timeout(Some(path_std_time::Duration::from_secs(2)))
        .expect("read timeout");
    let (writer_stream, _discard_stream) =
        path_std_os_unix_net::UnixStream::pair().expect("writer stream pair");
    let (mut reader, _writer) =
        crate::ui_client::connect_ui_streams(reader_stream, writer_stream, "tree-test", None)
            .expect("connect UI streams");
    let mut harness_writer = tau_proto::HarnessOutputWriter::new(&mut harness_stream);
    harness_writer
        .write_message(&HarnessOutputMessage::deliver_live(
            tau_proto::UnixMicros::now(),
            Event::HarnessNotice(tau_proto::HarnessNotice::diagnostic(
                tau_proto::notice_kind::HARNESS_NOTICE,
                "concurrent diagnostic",
                tau_proto::NoticeLevel::Info,
            )),
        ))
        .expect("write concurrent diagnostic");
    harness_writer
        .write_message(&HarnessOutputMessage::deliver_live(
            tau_proto::UnixMicros::now(),
            Event::HarnessNotice(tau_proto::HarnessNotice {
                kind: tau_proto::notice_kind::HARNESS_NOTICE.to_owned(),
                message: TREE_PREVIEW_PARITY_NOTICE.to_owned(),
                level: tau_proto::NoticeLevel::Info,
                purpose: tau_proto::NoticePurpose::Response,
            }),
        ))
        .expect("write tree result");
    harness_writer.flush().expect("flush tree result");

    let result = read_command_response(
        &mut reader,
        super::CommandReply::Notice,
        path_std_time::Instant::now() + path_std_time::Duration::from_secs(2),
    )
    .expect("read tree result");
    assert_eq!(result, TREE_PREVIEW_PARITY_NOTICE);
    let stdout = command_response_stdout_text(&result);
    assert_eq!(
        stdout.as_bytes(),
        format!("{TREE_PREVIEW_PARITY_NOTICE}\n").as_bytes()
    );
    assert!(
        stdout
            .chars()
            .all(|character| character == '\n' || !character.is_control())
    );
}

/// `:compact` must reach the harness instead of being sent as prompt text.
#[test]
fn compact_requests_compaction() {
    match event(":compact").expect("compact event") {
        Event::UiCompactRequest(req) => assert_eq!(req.session_id, SESSION_ID),
        other => panic!("expected UiCompactRequest, got {other:?}"),
    }
}

/// Local configuration commands are ignored by `tau send`; they only make
/// sense in chat UI.
#[test]
fn local_configuration_commands_are_ignored() {
    let command = ":fast";
    assert_eq!(event(command), None);
    assert!(
        run_send("definitely-not-running", command).is_ok(),
        "{command} must be a valid headless no-op"
    );
}

/// Role, model, and effort selection commands are forwarded to their distinct
/// control events.
#[test]
fn role_and_model_selection_commands_are_distinct() {
    assert_eq!(event(":role"), None);

    match event(":role reviewer").expect("role select") {
        Event::UiRoleSelect(select) => assert_eq!(select.role, "reviewer"),
        other => panic!("expected UiRoleSelect, got {other:?}"),
    }

    match event(":model test/model").expect("agent model select") {
        Event::UiAgentModelSelect(select) => {
            assert_eq!(select.session_id, SESSION_ID);
            assert_eq!(select.target_agent_id, None);
            assert_eq!(select.model.to_string(), "test/model");
        }
        other => panic!("expected UiAgentModelSelect, got {other:?}"),
    }

    assert_eq!(event(":model reviewer"), None);
    assert_eq!(event(":model "), None);

    match event(":effort 0.75").expect("agent effort select") {
        Event::UiAgentEffortSelect(select) => {
            assert_eq!(select.session_id, SESSION_ID);
            assert_eq!(select.target_agent_id, None);
            assert_eq!(select.effort, Some("0.75".parse().expect("effort")));
        }
        other => panic!("expected UiAgentEffortSelect, got {other:?}"),
    }
    assert_eq!(
        event(":effort reset"),
        Some(crate::ui_events::agent_effort_select(
            &SESSION_ID.parse().expect("session id"),
            None,
            None,
        ))
    );
    assert_eq!(event(":effort 1.1"), None);
}

/// `:role <role> delete` is the headless spelling for deleting a runtime
/// role override.
#[test]
fn role_delete_command_updates_roles() {
    match event(":role scratch delete").expect("role update") {
        Event::UiRoleUpdate(update) => {
            assert_eq!(update.role, "scratch");
            assert_eq!(update.action, UiRoleUpdateAction::Delete);
        }
        other => panic!("expected UiRoleUpdate, got {other:?}"),
    }
}

/// Headless execution requires explicit discovery and a named instance, never a
/// typed legacy shell event or a context append without a selected agent.
#[test]
fn shell_commands_require_endpoint_discovery() {
    let session = SESSION_ID.parse().expect("session");
    assert!(
        matches!(super::classify_send_line(&session, "!shell echo hi").expect("explicit shell"),
        super::SendLineDisposition::Shell(line) if line == "!shell echo hi")
    );
    assert!(super::classify_send_line(&session, "!!shell echo hi").is_err());
    assert!(super::classify_send_line(&session, "!! echo hi").is_err());
    assert!(event("!shell echo hi").is_none());
    assert_eq!(event("!!"), None);
    assert_eq!(event("!"), None);
}

/// Unrecognized text is submitted unchanged as a normal user prompt.
#[test]
fn normal_text_submits_user_prompt() {
    assert_eq!(prompt_text("explain this diff"), "explain this diff");
}

/// Ensures headless send does not retain aliases for the removed slash grammar.
#[test]
fn old_slash_commands_submit_as_prompt_text() {
    for line in ["/quit", "/tree", "/model test/model", "/skill demo"] {
        assert_eq!(prompt_text(line), line);
    }
}

/// Ensures headless send removes the doubled-colon escape before constructing
/// the canonical prompt event.
#[test]
fn literal_colon_escape_submits_canonical_prompt_text() {
    assert_eq!(prompt_text("::literal"), ":literal");
    assert_eq!(prompt_text("  ::literal"), ":literal");
    let Event::UiCreateAgent(request) = event("::skill demo").expect("literal prompt event") else {
        panic!("expected create-agent prompt");
    };
    assert_eq!(request.initial_prompt.as_deref(), Some(":skill demo"));
    assert!(request.literal);
}

/// Ensures headless literal Gmail OAuth finish prompts redact callback secrets
/// after canonicalization without broadening the exact shared matcher.
#[test]
fn literal_gmail_oauth_finish_prompt_is_redacted() {
    let Event::UiCreateAgent(request) = event(
        "  ::email auth google finish work \
         http://127.0.0.1:54321/?code=PLACEHOLDER_CODE&state=PLACEHOLDER_STATE",
    )
    .expect("literal prompt event") else {
        panic!("expected create-agent prompt");
    };
    let prompt = request.initial_prompt.as_deref().expect("initial prompt");
    assert_eq!(prompt, ":email auth google finish <redacted>");
    assert!(request.literal);
    assert!(!prompt.contains("PLACEHOLDER_CODE"));
    assert!(!prompt.contains("PLACEHOLDER_STATE"));

    assert_eq!(
        prompt_text(
            "::email auth google start work \
             http://127.0.0.1:54321/?code=PLACEHOLDER_CODE&state=PLACEHOLDER_STATE"
        ),
        ":email auth google start work \
         http://127.0.0.1:54321/?code=PLACEHOLDER_CODE&state=PLACEHOLDER_STATE"
    );
}

/// Ensures unknown colon commands do not silently become model prompts in the
/// headless parser.
#[test]
fn unknown_colon_commands_are_not_prompt_events() {
    assert_eq!(event(":unknown argument"), None);
    assert_eq!(event(":tree invalid"), None);
    let error = run_send("definitely-not-running", ":unknown argument")
        .expect_err("unknown command must fail before daemon lookup");
    assert!(error.to_string().contains("unknown or unsupported command"));
}

/// Ensures malformed interactive-only commands fail locally rather than being
/// silently accepted as headless no-ops.
#[test]
fn malformed_headless_noop_commands_fail_locally() {
    for line in [
        ":quit junk",
        ":new one two",
        ":ephemeral garbage",
        ":theme one two",
        ":set only-name",
        ":session nope",
        ":agent bogus",
    ] {
        let error = run_send("definitely-not-running", line)
            .expect_err("malformed command must fail before daemon lookup");
        assert!(
            error.to_string().contains("unknown or unsupported command"),
            "{line}: {error}"
        );
    }
}
