use std::io::Cursor;
use std::os::unix::net::UnixStream;
use std::time as path_std_time;

use tau_proto::{MessageItem, PromptOriginator, ProviderStopReason};

use super::*;

const HOSTILE_TEXT: &str = "A\x1b[31mB\x1b[0mC\x1b]52;c;WA==\x07D\u{009B}31mE";
const SAFE_TEXT: &str = "ABCDE";

/// Signals the first blocking protocol read so tests can inspect the uplink at
/// an exact pre-handoff cut without relying on sleeps.
struct HandoffReadCut {
    /// Client half of the real one-shot transport.
    stream: UnixStream,
    /// One notification before the first read.
    entered: Option<mpsc::Sender<()>>,
}

impl Read for HandoffReadCut {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if let Some(entered) = self.entered.take() {
            entered.send(()).expect("waiting test");
        }
        self.stream.read(bytes)
    }
}

/// Before the history handoff no work is sent. After it, the explicit role
/// wins over the announced role. Missing role evidence, a failed handoff or
/// an unwritable header sends no work.
#[test]
fn prompt_stdin_admits_subscription_and_resolves_role_before_sending_work() {
    for (outcome, announced_role, override_role, expected_role) in [
        ("success", Some("coordinator"), None, Some("coordinator")),
        (
            "success",
            Some("coordinator"),
            Some("reviewer"),
            Some("reviewer"),
        ),
        ("success", None, Some("reviewer"), Some("reviewer")),
        ("missing-role", None, None, None),
        ("header-error", Some("coordinator"), None, None),
        ("agent-error", Some("coordinator"), None, None),
        ("session-error", Some("coordinator"), None, None),
        ("disconnect", Some("coordinator"), None, None),
    ] {
        let (client, mut server) = UnixStream::pair().expect("pair");
        let client_writer = client.try_clone().expect("writer clone");
        let (entered_tx, entered) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let mut reader = tau_proto::PeerInputReader::new(Box::new(HandoffReadCut {
                stream: client,
                entered: Some(entered_tx),
            })
                as Box<dyn Read + Send>);
            let mut writer = tau_proto::PeerOutputWriter::new(io::BufWriter::new(Box::new(
                client_writer,
            )
                as Box<dyn Write + Send>));
            let mut headers = Vec::new();
            let mut unavailable = Cursor::new(&mut [][..]);
            let stderr: &mut dyn Write = if outcome == "header-error" {
                &mut unavailable
            } else {
                &mut headers
            };
            let result = submit_after_subscription(
                &mut reader,
                &mut writer,
                &"s1".parse().expect("session"),
                override_role,
                ":skill".to_owned(),
                stderr,
                OutputPolicy::NonTerminal,
            );
            (result, headers)
        });
        entered
            .recv_timeout(Duration::from_secs(2))
            .expect("waiting for handoff");
        server.set_nonblocking(true).expect("nonblocking cut");
        assert_eq!(
            server
                .read(&mut [0])
                .expect_err("no work before handoff")
                .kind(),
            io::ErrorKind::WouldBlock
        );
        server.set_nonblocking(false).expect("blocking protocol");
        server
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("deadline");
        let message = match outcome {
            "agent-error" => HarnessOutputMessage::deliver(Event::AgentReplayComplete(
                tau_proto::AgentReplayComplete {
                    timer_presets_pending: false,
                    agent_id: "a1".parse().expect("agent"),
                    session_id: Some("s1".parse().expect("session")),
                    error: Some("history failed".to_owned()),
                },
            )),
            "disconnect" => HarnessOutputMessage::Disconnect(tau_proto::Disconnect {
                reason: Some("closed before handoff".to_owned()),
            }),
            _ => HarnessOutputMessage::deliver(Event::SessionReplayComplete(
                tau_proto::SessionReplayComplete {
                    main_agent_id: None,
                    session_id: "s1".parse().expect("session"),
                    error: (outcome == "session-error").then(|| "busy".to_owned()),
                },
            )),
        };
        let mut output = tau_proto::HarnessOutputWriter::new(&mut server);
        if let Some(role) = announced_role {
            output
                .write_message(&HarnessOutputMessage::deliver(Event::HarnessRoleSelected(
                    tau_proto::HarnessRoleSelected {
                        role: role.to_owned(),
                        model: None,
                        context_window: None,
                        baseline_params: None,
                        model_params: Default::default(),
                    },
                )))
                .expect("startup role");
        }
        output.write_message(&message).expect("handoff");
        output.flush().expect("flush");
        let (result, headers) = worker.join().expect("worker");
        let mut input = tau_proto::HarnessInputReader::new(server);
        if let Some(role) = expected_role {
            result.expect("successful submission");
            assert_eq!(
                headers,
                format!("session_id: s1\nrole: {role}\n").as_bytes()
            );
            assert!(matches!(input.read_message().expect("request"),
                Some(HarnessInputMessage::Emit(emit))
                    if matches!(emit.event.as_ref(), Event::UiCreateAgent(request)
                        if request.role == role && request.literal
                            && request.initial_prompt.as_deref() == Some(":skill"))));
        } else {
            let error = result.err().expect("submission failed");
            if outcome == "missing-role" {
                assert!(matches!(
                    error,
                    CliError::Participant(message)
                        if message == "harness did not announce a startup role"
                ));
            } else if outcome == "header-error" {
                assert!(
                    matches!(error, CliError::Io(error) if error.kind() == io::ErrorKind::WriteZero)
                );
            }
            assert!(headers.is_empty());
        }
        assert!(
            input.read_message().expect("closed uplink").is_none(),
            "no work on rejection and no duplicate work after success"
        );
    }
}

fn create_result(
    request_id: &str,
    outcome: tau_proto::UiCreateAgentOutcome,
) -> HarnessOutputMessage {
    HarnessOutputMessage::deliver(Event::UiCreateAgentResult(tau_proto::UiCreateAgentResult {
        request_id: request_id.to_owned(),
        session_id: tau_proto::SessionId::parse("session-1").expect("session id"),
        outcome,
    }))
}

#[test]
fn prompt_stdin_subscribes_to_turn_boundaries_without_prompt_bodies() {
    let (client, server) = UnixStream::pair().expect("pair");
    let mut writer = OneShotWriter::new(io::BufWriter::new(Box::new(client)));
    subscribe_to_prompt_stdin_events(&mut writer, false).expect("subscribe");
    drop(writer);
    let mut reader = tau_proto::HarnessInputReader::new(server);
    let Some(HarnessInputMessage::Subscribe(sub)) = reader.read_message().expect("subscription")
    else {
        panic!("missing subscription");
    };
    let selectors = sub.live_selectors;
    assert!(selectors.contains(&EventSelector::Exact(EventName::HARNESS_ROLE_SELECTED)));
    assert!(selectors.contains(&EventSelector::Exact(EventName::AGENT_OUTER_TURN_FINISHED)));
    assert!(selectors.contains(&EventSelector::Exact(EventName::AGENT_PROMPT_STARTED)));
    assert!(!selectors.contains(&EventSelector::Exact(EventName::AGENT_PROMPT_CREATED)));
}

/// A matching create rejection must terminate admission immediately while an
/// unrelated result remains unable to satisfy the correlation.
#[test]
fn prompt_stdin_admission_reports_matching_rejection() {
    let (tx, rx) = mpsc::channel();
    tx.send(Ok(Some(create_result(
        "unrelated",
        tau_proto::UiCreateAgentOutcome::Created {
            agent_id: tau_proto::AgentId::parse("other-agent").expect("agent id"),
            initial_prompt: tau_proto::UiCreateAgentInitialPrompt::Queued,
        },
    ))))
    .expect("unrelated result");
    tx.send(Ok(Some(create_result(
        "wanted",
        tau_proto::UiCreateAgentOutcome::Rejected {
            reason: tau_proto::UiCreateAgentRejection::RoleUnavailable,
            message: "unknown role `missing`".to_owned(),
            agent_id: None,
        },
    ))))
    .expect("matching result");

    let error = wait_for_create_agent_admission_until(
        &rx,
        "wanted",
        &"session-1".parse().expect("valid id"),
        path_std_time::Instant::now() + Duration::from_secs(1),
    )
    .expect_err("rejection must fail");
    assert_eq!(
        error.to_string(),
        "create-agent request failed (role_unavailable): unknown role `missing`"
    );
}

/// The admission deadline is independent of provider execution and can expire
/// deterministically without sleeping when no result arrives.
#[test]
fn prompt_stdin_admission_timeout_is_bounded() {
    let (_tx, rx) = mpsc::channel();
    let error = wait_for_create_agent_admission_until(
        &rx,
        "wanted",
        &"session-1".parse().expect("valid id"),
        path_std_time::Instant::now()
            .checked_sub(Duration::from_secs(1))
            .expect("past deadline"),
    )
    .expect_err("elapsed admission deadline");
    assert_eq!(
        error.to_string(),
        "timed out after 10s waiting for create-agent admission"
    );
}

/// Acceptance ends only the admission phase; this helper does not impose a
/// deadline on the later provider-response receiver.
#[test]
fn prompt_stdin_admission_accepts_created_result() {
    let (tx, rx) = mpsc::channel();
    tx.send(Ok(Some(create_result(
        "wanted",
        tau_proto::UiCreateAgentOutcome::Created {
            agent_id: tau_proto::AgentId::parse("created-agent").expect("agent id"),
            initial_prompt: tau_proto::UiCreateAgentInitialPrompt::Queued,
        },
    ))))
    .expect("created result");
    wait_for_create_agent_admission_until(
        &rx,
        "wanted",
        &"session-1".parse().expect("valid id"),
        path_std_time::Instant::now() + Duration::from_secs(1),
    )
    .expect("created admission");
}

#[test]
fn admission_ignores_wrong_session_and_requires_queued_prompt() {
    let (tx, rx) = mpsc::channel();
    let agent_id = "main".parse::<tau_proto::AgentId>().expect("valid id");
    tx.send(Ok(Some(HarnessOutputMessage::deliver(
        Event::UiCreateAgentResult(tau_proto::UiCreateAgentResult {
            request_id: "wanted".to_owned(),
            session_id: "other".parse().expect("valid id"),
            outcome: UiCreateAgentOutcome::Created {
                agent_id: agent_id.clone(),
                initial_prompt: tau_proto::UiCreateAgentInitialPrompt::Queued,
            },
        }),
    ))))
    .expect("foreign result");
    tx.send(Ok(Some(create_result(
        "wanted",
        UiCreateAgentOutcome::Created {
            agent_id,
            initial_prompt: tau_proto::UiCreateAgentInitialPrompt::Absent,
        },
    ))))
    .expect("absent result");
    let err = wait_for_create_agent_admission_until(
        &rx,
        "wanted",
        &"session-1".parse().expect("valid id"),
        path_std_time::Instant::now() + Duration::from_secs(1),
    )
    .expect_err("must reject");
    assert!(err.to_string().contains("did not queue"));
}

fn bound_output(prompt: &str) -> OneShotOutput {
    OneShotOutput {
        agent_id: Some("main".parse().expect("valid id")),
        prompt_id: Some(prompt.parse().expect("valid id")),
        ..OneShotOutput::default()
    }
}

/// A user-originated terminal response from another agent cannot complete an
/// admitted prompt-stdin invocation on a busy shared daemon.
#[test]
fn prompt_stdin_ignores_unrelated_agent_after_admission() {
    let mut output = bound_output("ap-main-1");
    let mut unrelated =
        assistant_finished("ap-other-1", "foreign answer", ProviderStopReason::EndTurn);
    unrelated.agent_id = tau_proto::AgentId::parse("other").expect("agent id");

    assert!(
        !handle_prompt_stdin_message(
            HarnessOutputMessage::deliver(Event::ProviderResponseFinished(unrelated)),
            &mut output,
        )
        .expect("unrelated response")
    );
    assert!(output.final_response.is_none());
    assert!(
        handle_prompt_stdin_message(
            HarnessOutputMessage::deliver(Event::ProviderResponseFinished(assistant_finished(
                "ap-main-1",
                "owned answer",
                ProviderStopReason::EndTurn,
            ))),
            &mut output,
        )
        .expect("owned response")
    );
    assert_eq!(output.final_response.as_deref(), Some("owned answer"));
}

fn exec_turn(control: &ExecControl) -> (OneShotOutput, tau_proto::AgentPromptStarted) {
    let agent_id = tau_proto::AgentId::parse("main").expect("agent id");
    let session_id = tau_proto::SessionId::parse("session-1").expect("session id");
    let prompt_id = "ap-main-1".parse().expect("prompt id");
    let outer_turn_id = tau_proto::AgentOuterTurnId::for_prompt(&prompt_id);
    let output = OneShotOutput {
        agent_id: Some(agent_id.clone()),
        ctx_id: Some("prompt-1".to_owned()),
        session_id: Some(session_id.clone()),
        settlement: Some(Settlement::new(control.progress.clone())),
        ..OneShotOutput::default()
    };
    let started = tau_proto::AgentPromptStarted {
        compaction_recall_blob: None,
        agent_prompt_id: prompt_id,
        agent_id: agent_id.clone(),
        session_id: session_id.clone(),
        model: "fake/test".parse().expect("model id"),
        model_params: None,
        outer_turn_id: Some(outer_turn_id.clone()),
        operation: tau_proto::PromptOperation::Inference,
        originator: PromptOriginator::User,
        ctx_id: Some("prompt-1".to_owned()),
    };
    (output, started)
}

fn deliver(output: &mut OneShotOutput, event: Event) -> Result<bool, CliError> {
    handle_prompt_stdin_message(HarnessOutputMessage::deliver(event), output)
}

fn started_turn(exec: bool) -> (OneShotOutput, tau_proto::AgentPromptStarted) {
    let (mut output, started) = exec_turn(&ExecControl::new(Duration::ZERO));
    if !exec {
        output.settlement = None;
    }
    assert!(
        !deliver(&mut output, Event::AgentPromptStarted(started.clone())).expect("prompt start")
    );
    (output, started)
}

fn successor(start: &tau_proto::AgentPromptStarted, id: &str) -> tau_proto::AgentPromptStarted {
    tau_proto::AgentPromptStarted {
        agent_prompt_id: id.parse().expect("valid id"),
        ctx_id: None,
        ..start.clone()
    }
}

fn turn_end(start: &tau_proto::AgentPromptStarted) -> Event {
    Event::AgentOuterTurnFinished(tau_proto::AgentOuterTurnFinished {
        session_id: start.session_id.clone(),
        agent_id: start.agent_id.clone(),
        outer_turn_id: start.outer_turn_id.clone().expect("turn"),
        disposition: tau_proto::AgentOuterTurnDisposition::Settled,
        automatic_compaction_decision: None,
    })
}

fn canceled(start: &tau_proto::AgentPromptStarted) -> Event {
    Event::AgentPromptTerminated(AgentPromptTerminated {
        agent_id: start.agent_id.clone(),
        agent_prompt_id: start.agent_prompt_id.clone(),
        reason: tau_proto::AgentPromptTerminationReason::Canceled,
        originator: PromptOriginator::User,
        automatic_compaction_decision: None,
    })
}

#[test]
fn one_shot_only_follows_the_submitted_turn_across_retry_and_tools() -> Result<(), CliError> {
    for exec in [false, true] {
        let (mut output, start) = exec_turn(&ExecControl::new(Duration::ZERO));
        if !exec {
            output.settlement = None;
        }
        let mut foreign = successor(&start, "ap-main-9");
        foreign.outer_turn_id = Some(tau_proto::AgentOuterTurnId::for_prompt(
            &foreign.agent_prompt_id,
        ));
        for unrelated in [
            foreign.clone(),
            tau_proto::AgentPromptStarted {
                agent_id: "other".parse().expect("valid id"),
                ..start.clone()
            },
            tau_proto::AgentPromptStarted {
                session_id: "other".parse().expect("valid id"),
                ..start.clone()
            },
        ] {
            output.observe_start(unrelated);
            assert!(output.prompt_id.is_none());
        }
        output.observe_start(start.clone());
        foreign.ctx_id = start.ctx_id.clone();
        output.observe_start(foreign.clone());
        assert!(!deliver(&mut output, canceled(&foreign))?);
        assert!(!deliver(&mut output, turn_end(&foreign))?);
        let retry = successor(&start, "ap-main-2");
        output.observe_start(retry);
        for id in ["ap-main-9", "ap-main-1"] {
            assert!(!deliver(
                &mut output,
                Event::ProviderResponseUpdated(user_update(id, "foreign", Some("foreign")))
            )?);
            assert!(!deliver(
                &mut output,
                Event::ProviderResponseFinished(assistant_finished(
                    id,
                    "foreign",
                    ProviderStopReason::EndTurn
                ))
            )?);
        }
        assert!(output.response_by_prompt.is_empty());
        assert!(output.thinking_by_prompt.is_empty());
        assert!(output.final_response.is_none());
        assert!(!deliver(
            &mut output,
            Event::ProviderResponseFinished(assistant_finished(
                "ap-main-2",
                "",
                ProviderStopReason::ToolCalls
            ))
        )?);
        output.observe_start(successor(&start, "ap-main-3"));
        assert_eq!(
            deliver(
                &mut output,
                Event::ProviderResponseFinished(assistant_finished(
                    "ap-main-3",
                    "owned",
                    ProviderStopReason::EndTurn
                ))
            )?,
            !exec
        );
        if exec {
            assert!(deliver(&mut output, turn_end(&start))?);
        }
        assert_eq!(output.final_response.as_deref(), Some("owned"));
    }
    Ok(())
}

#[test]
fn prompt_stdin_fails_on_rewind_or_tool_turn_ending_without_an_answer() -> Result<(), CliError> {
    let (mut output, start) = started_turn(false);
    assert!(deliver(&mut output, canceled(&start)).is_err());
    let (mut output, start) = started_turn(false);
    assert!(!deliver(
        &mut output,
        Event::ProviderResponseFinished(assistant_finished(
            "ap-main-1",
            "",
            ProviderStopReason::ToolCalls
        ))
    )?);
    assert!(matches!(
        deliver(&mut output, turn_end(&start)),
        Err(CliError::PromptStdin(
            PromptStdinError::ExecutionFailed { .. }
        ))
    ));
    Ok(())
}

#[test]
fn oversized_delivery_without_prompt_created_reports_unplanned_failure() -> Result<(), CliError> {
    for exec in [false, true] {
        let (mut output, start) = started_turn(exec);
        let mut failed = assistant_finished("ap-main-2", "", ProviderStopReason::Error);
        failed.failure_kind = Some(tau_proto::ProviderFailureKind::EncodedMessageTooLarge);
        assert!(!deliver(
            &mut output,
            Event::ProviderResponseFinished(failed.clone())
        )?);
        failed.agent_prompt_id = start.agent_prompt_id;
        let error =
            deliver(&mut output, Event::ProviderResponseFinished(failed)).expect_err("must reject");
        assert!(error.to_string().contains("encoded_message_too_large"));
    }
    Ok(())
}

#[test]
fn one_shot_waits_through_planned_recovery_until_resumption_or_turn_end() -> Result<(), CliError> {
    use tau_proto::{ContextRecoveryDisposition as Recovery, ProviderFailureKind as Failure};
    for exec in [false, true] {
        for (failure, plan) in [
            (
                Failure::ContextWindowExceeded,
                Recovery::ReactiveCompactionPlanned,
            ),
            (
                Failure::EncodedMessageTooLarge,
                Recovery::OversizedDeliveryCompactionPlanned([0; 32]),
            ),
        ] {
            let mut overflow = assistant_finished("ap-main-1", "", ProviderStopReason::Error);
            overflow.failure_kind = Some(failure);
            overflow.recovery_disposition = plan;
            let (mut output, start) = started_turn(exec);
            assert!(!deliver(
                &mut output,
                Event::ProviderResponseFinished(overflow.clone())
            )?);
            assert!(deliver(&mut output, turn_end(&start)).is_err());

            let (mut output, start) = started_turn(exec);
            assert!(!deliver(
                &mut output,
                Event::ProviderResponseFinished(overflow)
            )?);
            output.observe_start(tau_proto::AgentPromptStarted {
                operation: tau_proto::PromptOperation::StandaloneCompaction,
                outer_turn_id: None,
                ..successor(&start, "ap-main-2")
            });
            assert!(!deliver(
                &mut output,
                Event::ProviderResponseFinished(assistant_finished(
                    "ap-main-2",
                    "summary",
                    ProviderStopReason::EndTurn
                ))
            )?);
            output.observe_start(successor(&start, "ap-main-3"));
            assert_eq!(
                deliver(
                    &mut output,
                    Event::ProviderResponseFinished(assistant_finished(
                        "ap-main-3",
                        "recovered",
                        ProviderStopReason::EndTurn
                    ))
                )?,
                !exec
            );
            if exec {
                assert!(deliver(&mut output, turn_end(&start))?);
            }
            assert_eq!(output.final_response.as_deref(), Some("recovered"));
        }
    }
    Ok(())
}

/// Deadline owner and worker report the same observation without provider text.
#[test]
fn exec_timeout_distinguishes_pending_inference_from_failed_attempts() {
    let owner = ExecControl::new(Duration::ZERO);
    let worker = owner.clone();
    let (mut output, started) = exec_turn(&worker);
    let mut deliver = |event| {
        assert!(
            !handle_prompt_stdin_message(HarnessOutputMessage::deliver(event), &mut output)
                .expect("active turn")
        );
    };
    let diagnostic = || owner.remaining().expect_err("deadline elapsed").to_string();
    assert_eq!(diagnostic(), "exec deadline elapsed");
    deliver(Event::AgentPromptStarted(started.clone()));
    let pending = diagnostic();
    assert!(pending.contains("inference pending; no failed attempt observed"));
    let successor = "ap-main-4"
        .parse::<tau_proto::AgentPromptId>()
        .expect("successor");
    let failed = tau_proto::ProviderAttemptFailed {
        dispatch_to_first_semantic_us: None,
        agent_id: started.agent_id.clone(),
        agent_prompt_id: started.agent_prompt_id.clone(),
        retry: tau_proto::ProviderRetryPlan {
            incomplete_thinking: false,
            episode_id: started.agent_prompt_id.clone(),
            successor_agent_prompt_id: successor.clone(),
            failed_attempts: 3,
            previous_delay_millis: 10_000,
            current_delay_millis: 10_000,
            category: tau_proto::ProviderRetryCategory::Overload,
            delay_millis: 11_132,
            not_before_unix_millis: 0,
        },
        error: Some(HOSTILE_TEXT.to_owned()),
        usage: None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,
        backend: None,
        provider_response_id: None,
        ws_pool_delta: None,
    };
    deliver(Event::ProviderAttemptFailed(
        tau_proto::ProviderAttemptFailed {
            agent_prompt_id: "ap-main-2".parse().expect("foreign prompt"),
            ..failed.clone()
        },
    ));
    assert_eq!(diagnostic(), pending);
    deliver(Event::ProviderAttemptFailed(failed));
    assert_eq!(
        diagnostic(),
        "exec deadline elapsed: failed provider attempts: 3; last failure: overload; retry pending; initial backoff: 11132 ms"
    );
    deliver(Event::AgentPromptStarted(tau_proto::AgentPromptStarted {
        agent_prompt_id: successor,
        ctx_id: None,
        ..started
    }));
    assert_eq!(
        diagnostic(),
        "exec deadline elapsed: failed provider attempts: 3; last failure: overload; retry in progress"
    );
    deliver(Event::ProviderResponseFinished(assistant_finished(
        "ap-main-4",
        "answer",
        ProviderStopReason::EndTurn,
    )));
    assert_eq!(diagnostic(), "exec deadline elapsed");
}

/// Exec follows automatic context recovery to the eventual owned response, and
/// waits for the exact outer turn to settle even after that response arrives.
#[test]
fn exec_waits_for_matching_outer_turn_after_provider_terminal() {
    let (mut output, started) = exec_turn(&ExecControl::new(Duration::ZERO));
    let agent_id = started.agent_id.clone();
    let session_id = started.session_id.clone();
    let outer_turn_id = started.outer_turn_id.clone().expect("outer turn");
    let mut deliver =
        |event| handle_prompt_stdin_message(HarnessOutputMessage::deliver(event), &mut output);
    let finished = tau_proto::AgentOuterTurnFinished {
        agent_id,
        session_id,
        outer_turn_id,
        disposition: tau_proto::AgentOuterTurnDisposition::Settled,
        automatic_compaction_decision: None,
    };
    assert!(!deliver(Event::AgentPromptStarted(started.clone())).expect("owned start"));
    assert!(
        !deliver(Event::ProviderResponseFinished(assistant_finished(
            "ap-main-2",
            "foreign answer",
            ProviderStopReason::EndTurn,
        )))
        .expect("wrong prompt is ignored")
    );
    assert!(matches!(
        deliver(Event::AgentOuterTurnFinished(finished.clone())),
        Err(CliError::Exec(ExecError::MissingResult))
    ));
    let mut overflow = assistant_finished("ap-main-1", "", ProviderStopReason::Error);
    overflow.failure_kind = Some(tau_proto::ProviderFailureKind::ContextWindowExceeded);
    overflow.recovery_disposition =
        tau_proto::ContextRecoveryDisposition::ReactiveCompactionPlanned;
    assert!(!deliver(Event::ProviderResponseFinished(overflow)).expect("planned recovery"));
    assert!(
        !deliver(Event::AgentPromptStarted(tau_proto::AgentPromptStarted {
            agent_prompt_id: "ap-main-3".parse().expect("successor prompt id"),
            ctx_id: None,
            ..started
        }))
        .expect("owned recovery successor")
    );
    assert!(
        !deliver(Event::ProviderResponseFinished(assistant_finished(
            "ap-main-3",
            "owned answer",
            ProviderStopReason::EndTurn,
        )))
        .expect("terminal answer still requires settlement")
    );
    assert!(
        !deliver(Event::AgentOuterTurnFinished(
            tau_proto::AgentOuterTurnFinished {
                session_id: tau_proto::SessionId::parse("foreign").expect("session id"),
                ..finished.clone()
            }
        ))
        .expect("wrong session is ignored")
    );
    assert!(deliver(Event::AgentOuterTurnFinished(finished)).expect("owned settlement"));
    assert_eq!(output.final_response.as_deref(), Some("owned answer"));
}

/// A pre-materialization failure must match all three create, agent, and prompt
/// identities before it can terminate the one-shot invocation.
#[test]
fn prompt_stdin_accepts_only_fully_correlated_prompt_failure() {
    let mut output = OneShotOutput {
        request_id: Some("request-1".to_owned()),
        agent_id: Some(tau_proto::AgentId::parse("main").expect("agent id")),
        ctx_id: Some("prompt-1".to_owned()),
        ..OneShotOutput::default()
    };
    let failed = tau_proto::AgentPromptFailed {
        recalled: false,
        request_id: "request-1".to_owned(),
        agent_id: tau_proto::AgentId::parse("other").expect("agent id"),
        ctx_id: "prompt-1".to_owned(),
        stage: tau_proto::AgentPromptFailureStage::Preprocessing,
        message: "failed to load skill".to_owned(),
    };
    assert!(
        !handle_prompt_stdin_message(
            HarnessOutputMessage::deliver(Event::AgentPromptFailed(failed.clone())),
            &mut output,
        )
        .expect("foreign failure must be ignored")
    );

    let error = handle_prompt_stdin_message(
        HarnessOutputMessage::deliver(Event::AgentPromptFailed(tau_proto::AgentPromptFailed {
            agent_id: tau_proto::AgentId::parse("main").expect("agent id"),
            ..failed
        })),
        &mut output,
    )
    .expect_err("matching failure must terminate");
    assert_eq!(
        error.to_string(),
        "initial prompt failed (preprocessing): failed to load skill"
    );
}

/// An owned unsuccessful provider terminal must fail the invocation instead of
/// printing partial output and exiting successfully.
#[test]
fn prompt_stdin_reports_owned_provider_failure() {
    let mut output = bound_output("ap-main-1");
    let mut finished = assistant_finished("ap-main-1", "partial", ProviderStopReason::Error);
    finished.error = Some("provider unavailable".to_owned());

    let error = handle_prompt_stdin_message(
        HarnessOutputMessage::deliver(Event::ProviderResponseFinished(finished)),
        &mut output,
    )
    .expect_err("owned provider error must fail");
    assert_eq!(
        error.to_string(),
        "initial prompt failed (execution): provider unavailable"
    );
    assert!(output.final_response.is_none());
}

fn user_update(spid: &str, text: &str, thinking: Option<&str>) -> ProviderResponseUpdated {
    let mut deltas = Vec::new();
    if let Some(thinking) = thinking.filter(|thinking| !thinking.is_empty()) {
        deltas.push(tau_proto::ProviderResponseTextDelta::ReasoningText {
            output_index: 0,
            kind: tau_proto::ReasoningTextKind::Summary,
            text: thinking.to_owned(),
        });
    }
    if !text.is_empty() {
        deltas.push(tau_proto::ProviderResponseTextDelta::Message {
            output_index: 0,
            text: text.to_owned(),
            phase: None,
        });
    }
    ProviderResponseUpdated {
        agent_prompt_id: spid
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
        agent_id: tau_proto::AgentId::parse("main").expect("agent id"),
        deltas,
        compaction: None,
        status: None,
        response_stats: None,
        originator: PromptOriginator::User,
    }
}

fn user_status_clear_update(spid: &str) -> ProviderResponseUpdated {
    ProviderResponseUpdated {
        agent_prompt_id: spid
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
        agent_id: tau_proto::AgentId::parse("main").expect("agent id"),
        deltas: Vec::new(),
        compaction: None,
        status: Some(tau_proto::ProviderResponseStatusUpdate {
            text: "retrying".to_owned(),
            clear_response: true,
            retry: None,
            native_tool: None,
        }),
        response_stats: None,
        originator: PromptOriginator::User,
    }
}

fn assistant_finished(
    spid: &str,
    text: &str,
    stop_reason: ProviderStopReason,
) -> ProviderResponseFinished {
    ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,

        agent_prompt_id: spid
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
        agent_id: tau_proto::AgentId::parse("main").expect("agent id"),
        output_items: vec![ContextItem::Message(MessageItem {
            provider_content: Vec::new(),
            role: ContextRole::Assistant,
            content: vec![ContentPart::Text {
                text: text.to_owned(),
            }],
            phase: None,
            responses_raw_json: None,
        })],
        stop_reason,
        originator: PromptOriginator::User,
        error: None,
        failure_kind: None,
        context_limit_telemetry: None,
        interrupted_retry: false,
        accepted_trailer_text: Vec::new(),
        full_tool_call_displays: Vec::new(),
        streamed_tool_items: Vec::new(),
        final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
        recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
        usage: None,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
    }
}

/// A reasoning-only length failure reports volume without quoting reasoning.
#[test]
fn prompt_stdin_reports_reasoning_only_length_volume() {
    let output = bound_output("sp-length");
    let mut finished = assistant_finished("sp-length", "", ProviderStopReason::Length);
    finished.backend = Some(tau_proto::ProviderBackend {
        kind: tau_proto::ProviderBackendKind::ChatCompletions,
        base_url: "http://localhost/v1".to_owned(),
        transport: tau_proto::ProviderBackendTransport::HttpSse,
        stale_chain_fallback: false,
    });
    finished.output_items = vec![ContextItem::ReasoningText(tau_proto::ReasoningTextItem {
        kind: tau_proto::ReasoningTextKind::Full,
        text: "🦀abc".to_owned(),
    })];
    assert_eq!(
        output.finished_failure(&finished).as_deref(),
        Some(
            "Output limit reached during reasoning (7 retained reasoning bytes). No assistant answer or executable tool call was produced."
        )
    );
    finished.usage = Some(tau_proto::ProviderTokenUsage {
        response_received_tokens: 8192,
        ..Default::default()
    });
    assert_eq!(
        output.finished_failure(&finished).as_deref(),
        Some(
            "Output limit reached during reasoning (8192 reported output tokens). No assistant answer or executable tool call was produced."
        )
    );
}

/// The one-shot client ignores streaming updates for display but keeps the
/// appended streaming deltas so finished turns can print reasoning blocks
/// and the final answer only once the agent is done.
#[test]
fn one_shot_output_waits_through_tool_calls_and_keeps_final_snapshots() {
    let mut output = bound_output("sp-tool");
    output.capture_update(&user_update("sp-tool", "", Some("plan v1")));
    output.capture_update(&user_update("sp-tool", "", Some(" final")));

    assert!(
        !output.capture_finished(&ProviderResponseFinished {
            dispatch_to_first_semantic_us: None,
            compaction_input_bytes: None,
            error_category: None,
            automatic_compaction_decision: None,
            output_length_disposition: tau_proto::OutputLengthDisposition::None,
            estimated_api_cost_rates: None,
            estimated_api_cost_increment: None,

            agent_prompt_id: "sp-tool"
                .parse::<tau_proto::AgentPromptId>()
                .expect("known-safe AgentPromptId must be valid"),
            agent_id: tau_proto::AgentId::parse("main").expect("agent id"),
            stop_reason: ProviderStopReason::ToolCalls,
            error: None,
            failure_kind: None,
            context_limit_telemetry: None,
            interrupted_retry: false,
            accepted_trailer_text: Vec::new(),
            full_tool_call_displays: Vec::new(),
            streamed_tool_items: Vec::new(),
            final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
            recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
            originator: PromptOriginator::User,
            output_items: Vec::new(),
            usage: None,
            compaction_original_input_tokens: None,
            compaction_output_tokens: None,
            backend: None,
            provider_attempt: Default::default(),
            provider_response_id: None,
            ws_pool_delta: None,
        })
    );

    output.prompt_id = Some("sp-final".parse().expect("valid id"));
    output.capture_update(&user_update(
        "sp-final",
        "streamed answer",
        Some("answer plan"),
    ));
    assert!(output.capture_finished(&assistant_finished(
        "sp-final",
        "final answer",
        ProviderStopReason::EndTurn,
    )));

    assert_eq!(output.thinking_blocks, vec!["plan v1 final", "answer plan"]);
    assert_eq!(output.final_response.as_deref(), Some("final answer"));
}

/// Explicit nonterminal responses keep one-shot clients waiting; stable partial
/// text is never substituted for the final-answer summary, even from deltas.
#[test]
fn one_shot_waits_for_explicit_continuation_and_excludes_partial_summary() {
    let mut output = bound_output("sp-partial");
    output.capture_update(&user_update("sp-partial", "Stable fragment", None));
    let mut partial = assistant_finished(
        "sp-partial",
        "Stable fragment",
        ProviderStopReason::Continue,
    );
    if let ContextItem::Message(message) = &mut partial.output_items[0] {
        message.phase = Some(tau_proto::MessagePhase::PartialAnswer);
    }
    assert!(!output.capture_finished(&partial));
    assert!(output.final_response.is_none());
    // Phase is not lifecycle authority: a genuine end-turn still ends the wait,
    // but cannot label partial text as its final summary.
    partial.stop_reason = ProviderStopReason::EndTurn;
    assert!(output.capture_finished(&partial));
    assert!(output.final_response.is_none());
    output.prompt_id = Some("sp-final".parse().expect("valid id"));
    assert!(output.capture_finished(&assistant_finished(
        "sp-final",
        "Final",
        ProviderStopReason::EndTurn
    )));
    assert_eq!(output.final_response.as_deref(), Some("Final"));
}

/// A Working trailer can challenge even the first tool-free terminal. Keep
/// waiting, and never restore consumed control text from provisional deltas.
#[test]
fn one_shot_final_response_trailer_waits_for_acceptance() {
    let mut output = bound_output("sp-working");
    let mut candidate =
        assistant_finished("sp-working", "Still working", ProviderStopReason::EndTurn);
    candidate.final_status_disposition = tau_proto::FinalStatusDisposition::Challenged;
    assert!(!output.capture_finished(&candidate));
    output.prompt_id = Some("sp-done".parse().expect("valid id"));
    output.capture_update(&user_update("sp-done", "tau-status: done - Finished", None));
    assert!(output.capture_finished(&assistant_finished(
        "sp-done",
        "",
        ProviderStopReason::EndTurn
    )));
    assert_eq!(output.final_response, None);
}

/// A planned output-length source is an intermediate boundary, while the
/// successor's incomplete terminal ends the one-shot wait without inventing a
/// successful assistant answer.
#[test]
fn one_shot_output_waits_for_length_successor_and_preserves_incomplete_reasoning() {
    let mut output = bound_output("sp-length-source");
    let mut source = assistant_finished("sp-length-source", "", ProviderStopReason::Length);
    source.output_items = vec![ContextItem::ReasoningText(tau_proto::ReasoningTextItem {
        kind: tau_proto::ReasoningTextKind::Full,
        text: "source reasoning".to_owned(),
    })];
    source.output_length_disposition = tau_proto::OutputLengthDisposition::ContinuationPlanned {
        outer_turn_id: tau_proto::AgentOuterTurnId::for_prompt(&source.agent_prompt_id),
        successor_agent_prompt_id: "sp-length-successor".parse().expect("successor prompt id"),
        ordinal: 1,
        limit: 1,
    };
    assert!(!output.capture_finished(&source));
    assert_eq!(output.thinking_blocks, vec!["source reasoning"]);
    assert_eq!(output.final_response, None);

    output.prompt_id = Some("sp-length-successor".parse().expect("valid id"));
    let mut successor = assistant_finished("sp-length-successor", "", ProviderStopReason::Length);
    successor.output_items = vec![ContextItem::ReasoningText(tau_proto::ReasoningTextItem {
        kind: tau_proto::ReasoningTextKind::Full,
        text: "incomplete successor reasoning".to_owned(),
    })];
    successor.output_length_disposition =
        tau_proto::OutputLengthDisposition::ContinuationTerminal {
            outer_turn_id: tau_proto::AgentOuterTurnId::for_prompt(&source.agent_prompt_id),
            source_agent_prompt_id: source.agent_prompt_id,
            ordinal: 1,
            outcome: tau_proto::OutputLengthContinuationOutcome::Incomplete,
            outer_turn_finish_owed: true,
        };
    assert!(output.capture_finished(&successor));
    assert_eq!(
        output.thinking_blocks,
        vec!["source reasoning", "incomplete successor reasoning"]
    );
    assert_eq!(output.final_response, None);
}

/// The real one-shot event path must ignore the planned source terminal and
/// complete only from the reserved successor.
#[test]
fn prompt_stdin_planned_length_waits_then_successor_succeeds() {
    let (mut output, started) = started_turn(false);
    let mut source = assistant_finished("ap-main-1", "", ProviderStopReason::Length);
    source.output_items = vec![ContextItem::ReasoningText(tau_proto::ReasoningTextItem {
        kind: tau_proto::ReasoningTextKind::Full,
        text: "source reasoning".to_owned(),
    })];
    source.output_length_disposition = tau_proto::OutputLengthDisposition::ContinuationPlanned {
        outer_turn_id: tau_proto::AgentOuterTurnId::for_prompt(&source.agent_prompt_id),
        successor_agent_prompt_id: "ap-main-2".parse().expect("successor prompt id"),
        ordinal: 1,
        limit: 1,
    };
    assert!(
        !handle_prompt_stdin_message(
            HarnessOutputMessage::deliver(Event::ProviderResponseFinished(source)),
            &mut output,
        )
        .expect("planned source remains pending")
    );
    output.observe_start(successor(&started, "ap-main-2"));
    assert!(
        handle_prompt_stdin_message(
            HarnessOutputMessage::deliver(Event::ProviderResponseFinished(assistant_finished(
                "ap-main-2",
                "finished answer",
                ProviderStopReason::EndTurn,
            ))),
            &mut output,
        )
        .expect("successor completes")
    );
    assert_eq!(output.final_response.as_deref(), Some("finished answer"));
}

/// Every unplanned Length shape must terminate one-shot mode unsuccessfully
/// with its shape-specific safe diagnostic.
#[test]
fn prompt_stdin_terminal_length_variants_fail_with_exact_diagnostic() {
    let mut cases = Vec::new();
    let mut reasoning = assistant_finished("ap-main-1", "", ProviderStopReason::Length);
    reasoning.output_items = vec![ContextItem::ReasoningText(tau_proto::ReasoningTextItem {
        kind: tau_proto::ReasoningTextKind::Full,
        text: "hidden partial reasoning".to_owned(),
    })];
    cases.push((
        reasoning,
        "Model reached its output-token limit before completing the turn. No assistant answer or executable tool call was produced.",
    ));
    cases.push((
        assistant_finished("ap-main-2", "partial prose", ProviderStopReason::Length),
        "Model reached its output-token limit before completing the turn. The displayed response may be incomplete.",
    ));
    let mut tool_call = assistant_finished("ap-main-3", "", ProviderStopReason::Length);
    tool_call.output_items = vec![ContextItem::ToolCall(tau_proto::ToolCallItem {
        call_id: "truncated-call".into(),
        name: tau_proto::ToolName::new("shell"),
        tool_type: tau_proto::ToolType::Function,
        arguments: tau_proto::CborValue::Map(Vec::new()),
        raw_arguments_json: None,
        responses_envelope: None,
    })];
    cases.push((
        tool_call,
        "Model reached its output-token limit while producing a tool call. The incomplete call was not executed.",
    ));

    for (finished, diagnostic) in cases {
        let mut output = bound_output(finished.agent_prompt_id.as_str());
        let error = handle_prompt_stdin_message(
            HarnessOutputMessage::deliver(Event::ProviderResponseFinished(finished)),
            &mut output,
        )
        .expect_err("terminal length must fail");
        assert_eq!(
            error.to_string(),
            format!("initial prompt failed (execution): {diagnostic}")
        );
        assert!(output.final_response.is_none());
        assert!(output.thinking_blocks.is_empty());
    }
}

/// Some provider paths may have accumulated streaming text but no final
/// assistant message item; fall back to accumulated deltas rather than
/// printing nothing.
#[test]
fn one_shot_output_falls_back_to_latest_streaming_text() {
    let mut output = bound_output("sp-final");
    output.capture_update(&user_update("sp-final", "partial", None));
    output.capture_update(&user_update("sp-final", "complete", None));

    assert!(
        output.capture_finished(&ProviderResponseFinished {
            dispatch_to_first_semantic_us: None,
            compaction_input_bytes: None,
            error_category: None,
            automatic_compaction_decision: None,
            output_length_disposition: tau_proto::OutputLengthDisposition::None,
            estimated_api_cost_rates: None,
            estimated_api_cost_increment: None,

            agent_prompt_id: "sp-final"
                .parse::<tau_proto::AgentPromptId>()
                .expect("known-safe AgentPromptId must be valid"),
            agent_id: tau_proto::AgentId::parse("main").expect("agent id"),
            stop_reason: ProviderStopReason::EndTurn,
            error: None,
            failure_kind: None,
            context_limit_telemetry: None,
            interrupted_retry: false,
            accepted_trailer_text: Vec::new(),
            full_tool_call_displays: Vec::new(),
            streamed_tool_items: Vec::new(),
            final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
            recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
            originator: PromptOriginator::User,
            output_items: Vec::new(),
            usage: None,
            compaction_original_input_tokens: None,
            compaction_output_tokens: None,
            backend: None,
            provider_attempt: Default::default(),
            provider_response_id: None,
            ws_pool_delta: None,
        })
    );

    assert_eq!(output.final_response.as_deref(), Some("partialcomplete"));
}

/// Provider retry/status resets must clear stale failed-attempt fallback text
/// so one-shot mode does not print reasoning or answer text from replaced work.
#[test]
fn one_shot_output_status_clear_resets_streaming_fallback() {
    let mut output = bound_output("sp-final");
    output.capture_update(&user_update("sp-final", "bad", Some("bad plan")));
    output.capture_update(&user_status_clear_update("sp-final"));
    output.capture_update(&user_update("sp-final", "good", Some("good plan")));

    assert!(
        output.capture_finished(&ProviderResponseFinished {
            dispatch_to_first_semantic_us: None,
            compaction_input_bytes: None,
            error_category: None,
            automatic_compaction_decision: None,
            output_length_disposition: tau_proto::OutputLengthDisposition::None,
            estimated_api_cost_rates: None,
            estimated_api_cost_increment: None,

            agent_prompt_id: "sp-final"
                .parse::<tau_proto::AgentPromptId>()
                .expect("known-safe AgentPromptId must be valid"),
            agent_id: tau_proto::AgentId::parse("main").expect("agent id"),
            stop_reason: ProviderStopReason::EndTurn,
            error: None,
            failure_kind: None,
            context_limit_telemetry: None,
            interrupted_retry: false,
            accepted_trailer_text: Vec::new(),
            full_tool_call_displays: Vec::new(),
            streamed_tool_items: Vec::new(),
            final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
            recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
            originator: PromptOriginator::User,
            output_items: Vec::new(),
            usage: None,
            compaction_original_input_tokens: None,
            compaction_output_tokens: None,
            backend: None,
            provider_attempt: Default::default(),
            provider_response_id: None,
            ws_pool_delta: None,
        })
    );

    assert_eq!(output.thinking_blocks, vec!["good plan"]);
    assert_eq!(output.final_response.as_deref(), Some("good"));
}

/// Prompt-stdin keeps stdout machine-friendly by routing provider reasoning
/// separately to stderr, so redirecting stderr leaves only the final answer.
#[test]
fn one_shot_output_writes_thinking_to_stderr_and_answer_to_stdout() {
    let output = OneShotOutput {
        thinking_blocks: vec!["first plan".to_owned(), "final plan".to_owned()],
        final_response: Some("answer".to_owned()),
        ..OneShotOutput::default()
    };
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();

    output
        .write_to(
            &mut stdout,
            OutputPolicy::NonTerminal,
            &mut stderr,
            OutputPolicy::NonTerminal,
        )
        .expect("write one-shot output");

    assert_eq!(stdout, b"answer\n");
    assert_eq!(stderr, b"first plan\n\nfinal plan\n");
}

/// Terminal-item answer and reasoning bodies use their own descriptor policies,
/// covering ESC CSI, OSC through BEL, and C1 CSI without changing framing.
#[test]
fn one_shot_terminal_items_sanitize_each_terminal_destination_independently() {
    let mut finished = assistant_finished("sp-final", HOSTILE_TEXT, ProviderStopReason::EndTurn);
    finished.output_items.insert(
        0,
        ContextItem::ReasoningText(tau_proto::ReasoningTextItem {
            kind: tau_proto::ReasoningTextKind::Summary,
            text: HOSTILE_TEXT.to_owned(),
        }),
    );
    let mut output = bound_output("sp-final");
    assert!(output.capture_finished(&finished));

    for (stdout_policy, stderr_policy, expected_stdout, expected_stderr) in [
        (
            OutputPolicy::Terminal,
            OutputPolicy::NonTerminal,
            format!("{SAFE_TEXT}\n").into_bytes(),
            format!("{HOSTILE_TEXT}\n").into_bytes(),
        ),
        (
            OutputPolicy::NonTerminal,
            OutputPolicy::Terminal,
            format!("{HOSTILE_TEXT}\n").into_bytes(),
            format!("{SAFE_TEXT}\n").into_bytes(),
        ),
    ] {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        output
            .write_to(&mut stdout, stdout_policy, &mut stderr, stderr_policy)
            .expect("write terminal items");
        assert_eq!(stdout, expected_stdout);
        assert_eq!(stderr, expected_stderr);
    }
}

/// Streaming fallback retains the same destination-sensitive policy as final
/// items, including two-block reasoning separators and each trailing LF.
#[test]
fn one_shot_streaming_fallback_uses_destination_policy_and_existing_framing() {
    let mut output = bound_output("sp-tool");
    output.capture_update(&user_update("sp-tool", "", Some(HOSTILE_TEXT)));
    assert!(!output.capture_finished(&ProviderResponseFinished {
        automatic_compaction_decision: None,
        output_items: Vec::new(),
        stop_reason: ProviderStopReason::ToolCalls,
        ..assistant_finished("sp-tool", "", ProviderStopReason::ToolCalls)
    }));
    output.prompt_id = Some("sp-final".parse().expect("valid id"));
    output.capture_update(&user_update("sp-final", HOSTILE_TEXT, Some(HOSTILE_TEXT)));
    assert!(output.capture_finished(&ProviderResponseFinished {
        automatic_compaction_decision: None,
        output_items: Vec::new(),
        ..assistant_finished("sp-final", "", ProviderStopReason::EndTurn)
    }));

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    output
        .write_to(
            &mut stdout,
            OutputPolicy::NonTerminal,
            &mut stderr,
            OutputPolicy::Terminal,
        )
        .expect("write streaming fallback");
    assert_eq!(stdout, format!("{HOSTILE_TEXT}\n").as_bytes());
    assert_eq!(stderr, format!("{SAFE_TEXT}\n\n{SAFE_TEXT}\n").as_bytes());
}

/// Prompt-failure, provider-failure, and admission-rejection bodies sanitize
/// only for terminal stderr while their fixed prefixes remain unchanged.
#[test]
fn prompt_stdin_error_policy_sanitizes_only_dynamic_terminal_bodies() {
    let expected_prefixes = [
        "create-agent request failed (role_unavailable): ",
        "initial prompt failed (preprocessing): ",
        "initial prompt failed (execution): ",
    ];

    for (policy, expected_body) in [
        (OutputPolicy::Terminal, SAFE_TEXT),
        (OutputPolicy::NonTerminal, HOSTILE_TEXT),
    ] {
        for (error, prefix) in hostile_prompt_stdin_errors()
            .into_iter()
            .zip(expected_prefixes)
        {
            let rendered = sanitize_prompt_stdin_error(error, policy);
            assert_eq!(rendered.to_string(), format!("{prefix}{expected_body}"));
        }
    }
}

/// Construct every prompt-stdin error variant with a dynamic body.
fn hostile_prompt_stdin_errors() -> [CliError; 3] {
    [
        CliError::PromptStdin(PromptStdinError::Rejected {
            reason: tau_proto::UiCreateAgentRejection::RoleUnavailable,
            message: HOSTILE_TEXT.to_owned(),
        }),
        CliError::PromptStdin(PromptStdinError::PromptFailed {
            stage: tau_proto::AgentPromptFailureStage::Preprocessing,
            message: HOSTILE_TEXT.to_owned(),
        }),
        CliError::PromptStdin(PromptStdinError::ExecutionFailed {
            message: HOSTILE_TEXT.to_owned(),
        }),
    ]
}

/// Role values share stderr's injected policy, preserving plain multiline
/// Unicode while removing the full hostile control-sequence matrix on a TTY.
#[test]
fn prompt_stdin_role_uses_stderr_destination_policy() {
    let plain = "réviewer\nsecond line";
    assert_eq!(
        OutputPolicy::Terminal.dynamic_text(plain),
        OutputPolicy::NonTerminal.dynamic_text(plain),
    );
    assert_eq!(OutputPolicy::Terminal.dynamic_text(HOSTILE_TEXT), SAFE_TEXT,);
    assert_eq!(
        OutputPolicy::NonTerminal.dynamic_text(HOSTILE_TEXT),
        HOSTILE_TEXT,
    );

    for (policy, expected_role) in [
        (OutputPolicy::Terminal, SAFE_TEXT),
        (OutputPolicy::NonTerminal, HOSTILE_TEXT),
    ] {
        let mut stderr = Vec::new();
        write_prompt_stdin_headers(&mut stderr, "session-1", HOSTILE_TEXT, policy)
            .expect("headers");
        assert_eq!(
            stderr,
            format!("session_id: session-1\nrole: {expected_role}\n").as_bytes(),
        );
    }
}

/// Both the initial task and a correction carry the same optional native hint
/// over the real UI transport, but are separate requests on one root.
#[test]
fn exec_schema_reaches_both_submissions() -> Result<(), CliError> {
    let file = tempfile::NamedTempFile::new()?;
    let expected = serde_json::json!({"type":"integer"});
    std::fs::write(file.path(), expected.to_string())?;
    let schema = ResponseSchema::load(file.path())?;
    let session = "script".parse().expect("session");
    let agent = "classify".parse().expect("agent");
    let (client, server) = UnixStream::pair()?;
    let mut writer = OneShotWriter::new(io::BufWriter::new(Box::new(client)));
    let initial = submit_prompt(
        &mut writer,
        &session,
        "classify",
        "task".to_owned(),
        Some(&schema),
    )?;
    let text = schema.correction("false", 0)?.expect("correction");
    let mut followup = submit_correction(&mut writer, &session, &agent, 1, text, Some(&schema))?;
    drop(writer);
    let mut reader = tau_proto::HarnessInputReader::new(server);
    let mut next = || {
        let Some(HarnessInputMessage::Emit(emit)) = reader.read_message().expect("frame") else {
            panic!("expected submission")
        };
        *emit.event
    };
    let Event::UiCreateAgent(task) = next() else {
        panic!("create agent")
    };
    let Event::UiPromptSubmitted(correction) = next() else {
        panic!("prompt")
    };
    assert_eq!(task.response_schema.as_deref(), Some(&expected));
    assert_eq!(correction.response_schema, task.response_schema);
    assert_eq!(task.ctx_id.as_ref(), Some(&initial.ctx_id));
    assert_eq!(correction.ctx_id, followup.ctx_id);
    assert_ne!(task.ctx_id, correction.ctx_id);
    assert_eq!(correction.agent_id, agent);
    assert_eq!(correction.session_id, session);
    let (_, mut started) = exec_turn(&ExecControl::new(Duration::ZERO));
    started.agent_id = agent;
    started.ctx_id = correction.ctx_id;
    followup.observe_start(started.clone());
    assert!(followup.prompt_id.is_none());
    started.session_id = session;
    followup.observe_start(started);
    assert!(followup.prompt_id.is_some());
    Ok(())
}

/// A foreground answer must match the latest prompt in the admitted outer
/// turn. Only exec waits for its settlement before passing it to the schema.
#[test]
fn one_shot_exec_final_requires_the_exact_turn_and_prompt() {
    for exec in [false, true] {
        let (mut output, start) = exec_turn(&ExecControl::new(Duration::ZERO));
        if !exec {
            output.settlement = None;
        }
        let mut deliver = |event| {
            handle_prompt_stdin_message(HarnessOutputMessage::deliver(event), &mut output)
                .expect("delivery")
        };
        assert!(!deliver(Event::AgentPromptStarted(start.clone())));
        assert!(!deliver(Event::ToolResultDisplay(
            tau_proto::ToolResultDisplay {
                call_id: "intermediate".into(),
                tool_name: tau_proto::ToolName::new("exec"),
                tool_type: tau_proto::ToolType::Function,
                kind: tau_proto::ToolResultKind::Final,
                display: Some(tau_proto::ToolUseState {
                    conversation_text: Some("not the structured answer".into()),
                    ..Default::default()
                }),
                originator: PromptOriginator::User,
            }
        )));
        let successor = tau_proto::AgentPromptStarted {
            agent_prompt_id: "ap-main-2".parse().expect("prompt"),
            ctx_id: None,
            ..start.clone()
        };
        assert!(!deliver(Event::AgentPromptStarted(successor.clone())));
        let answer = tau_proto::AgentExecFinal {
            agent_id: successor.agent_id,
            agent_prompt_id: successor.agent_prompt_id,
            outer_turn_id: successor.outer_turn_id.expect("outer turn"),
            call_id: "call".into(),
            through: tau_proto::AgentHead::Root,
            text: "literal β\r\n\ntau-status: waiting - raw".into(),
        };
        for foreign in [
            tau_proto::AgentExecFinal {
                agent_id: "other".parse().expect("agent"),
                ..answer.clone()
            },
            tau_proto::AgentExecFinal {
                agent_prompt_id: start.agent_prompt_id,
                ..answer.clone()
            },
            tau_proto::AgentExecFinal {
                outer_turn_id: tau_proto::AgentOuterTurnId::for_prompt(&answer.agent_prompt_id),
                ..answer.clone()
            },
        ] {
            assert!(!deliver(Event::AgentExecFinal(foreign)));
        }
        assert!(output.final_response.is_none());
        let done = handle_prompt_stdin_message(
            HarnessOutputMessage::deliver(Event::AgentExecFinal(answer.clone())),
            &mut output,
        )
        .expect("answer");
        assert_eq!(done, !exec);
        if exec {
            let finish = tau_proto::AgentOuterTurnFinished {
                session_id: start.session_id,
                agent_id: answer.agent_id,
                outer_turn_id: answer.outer_turn_id,
                disposition: tau_proto::AgentOuterTurnDisposition::Settled,
                automatic_compaction_decision: None,
            };
            assert!(
                handle_prompt_stdin_message(
                    HarnessOutputMessage::deliver(Event::AgentOuterTurnFinished(finish)),
                    &mut output,
                )
                .expect("settled")
            );
        }
        assert_eq!(output.final_response, Some(answer.text));
    }
}
