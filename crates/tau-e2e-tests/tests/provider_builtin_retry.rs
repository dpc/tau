//! Exact production provider-builtin subprocess acceptance.
#![cfg(target_os = "linux")]

#[path = "provider_builtin_retry/daemon_guard.rs"]
mod daemon_guard;
#[path = "provider_builtin_retry/discovery.rs"]
mod discovery;
#[path = "provider_builtin_retry/images.rs"]
mod images;
#[path = "provider_builtin_retry/lifecycle.rs"]
mod lifecycle;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::{io, thread};

use daemon_guard::DaemonGuard;
use lifecycle::Lifecycle;
use tau_e2e_tests::{
    CapturedChatRequest, DurableSnapshot, PROVIDER_BUILTIN_SESSION, ProviderBuiltinFixture,
};
use tau_proto::{
    ClientKind, Event, EventName, EventSelector, HarnessInputMessage, HarnessOutputMessage, Hello,
    RetryPromptRequestId, RetryPromptStatus, Subscribe, UiCreateAgent, UiPromptSubmitted,
    UiRetryPrompt,
};
use tau_socket::{SocketPeer, SocketReceive, SocketTransportError};

const P1: &str = "first retry prompt";
const P2: &str = "later prompt";
/// Exact deterministic tool executable built for this test target.
const DUMMY_TOOL: &str = env!("CARGO_BIN_EXE_tau-e2e-test-dummy");
/// Outer deadlock guard for daemon startup and each causally signaled live
/// event.
const EVENT_WATCHDOG: Duration = Duration::from_secs(30);

/// Exercises a real 429 scheduler park and manual retry release through the
/// exact provider-builtin executable, preventing a retry from duplicating a
/// durable turn or leaving its shared cooldown stuck after a successful probe.
#[test]
fn provider_builtin_manual_retry_releases_parked_cooldown() -> Result<(), Box<dyn std::error::Error>>
{
    let Some(provider_bin) = provider_builtin_binary()? else {
        eprintln!(
            "skipping provider-builtin retry E2E: \
             set TAU_E2E_PROVIDER_BUILTIN_BIN to the exact candidate binary"
        );
        return Ok(());
    };
    let fixture = ProviderBuiltinFixture::new(
        "provider_builtin_manual_retry_releases_parked_cooldown",
        provider_bin,
    )?;
    let socket = fixture.socket_path();
    fixture.mark_daemon_started();
    let daemon = DaemonGuard::spawn(&fixture, &socket)?;
    let mut peer = connect_ui(&socket)?;
    let mut lifecycle = Lifecycle::default();

    create_p1(&mut peer)?;
    eprintln!("provider-builtin retry E2E: submitted P1; waiting for creation");
    let p1 = wait_for_created(&mut peer, &mut lifecycle, "p1")?;
    eprintln!("provider-builtin retry E2E: P1 created; waiting for throttle");
    let retry = wait_for_retry_update(&mut peer, &mut lifecycle, &p1.agent_prompt_id)?;
    assert!(
        retry.deltas.is_empty(),
        "retry update emitted semantic output"
    );
    let status = retry.status.as_ref().ok_or("retry update omitted status")?;
    assert!(
        status.clear_response,
        "retry update did not clear prior response"
    );
    let retry = status
        .retry
        .as_ref()
        .ok_or("retry update omitted retry facts")?;
    assert_eq!(
        retry.category,
        tau_proto::ProviderRetryCategory::Throttle,
        "unexpected retry category with status text {:?}",
        status.text
    );
    assert_eq!(retry.attempt, 1);
    assert!(
        86_400 <= retry.next_retry_delay_secs,
        "Retry-After hint was not retained: {}",
        retry.next_retry_delay_secs
    );
    eprintln!("provider-builtin retry E2E: throttle received; waiting for request 1");
    let request1 = match fixture.recv_request() {
        Ok(request) => request,
        Err(error) => {
            return Err(format!("{error}; daemon diagnostic: {}", daemon.diagnostic()?).into());
        }
    };
    assert_chat_request(&request1)?;
    assert_eq!(
        request1.body["response_format"]["json_schema"]["schema"]["type"],
        "string"
    );
    assert_one_user_turn(&request1, P1, "system")?;
    fixture.require_no_ready_request()?;
    lifecycle.require_parked(&p1.agent_prompt_id)?;
    require_no_terminal_ready(&mut peer, &mut lifecycle)?;
    eprintln!("provider-builtin retry E2E: P1 parked; requesting manual retry");

    peer.send(&HarnessInputMessage::emit(Event::UiRetryPrompt(
        UiRetryPrompt {
            request_id: RetryPromptRequestId::parse("provider-builtin-retry")?,
            session_id: session_id(),
            target_agent_id: Some(p1.agent_id.clone()),
            agent_prompt_id: None,
        },
    )))?;
    wait_for_retry_accepted(&mut peer, &mut lifecycle)?;
    fixture.release_accepted_retry()?;
    eprintln!("provider-builtin retry E2E: retry accepted; waiting for request 2");
    let request2 = fixture.recv_request()?;
    eprintln!("provider-builtin retry E2E: request 2 received; waiting for P1 terminal");
    assert_chat_request(&request2)?;
    assert_eq!(request1.body["model"], request2.body["model"]);
    assert_eq!(request1.body["messages"], request2.body["messages"]);
    assert_one_user_turn(&request2, P1, "system")?;
    fixture.require_no_ready_request()?;

    let successor = wait_for_retry_created(&mut peer, &mut lifecycle, &p1)?;
    wait_for_finished(
        &mut peer,
        &mut lifecycle,
        &successor.agent_prompt_id,
        "P1 complete",
    )?;
    lifecycle.require_finished(&successor.agent_prompt_id)?;
    eprintln!("provider-builtin retry E2E: P1 finished; submitting P2");

    submit_p2(&mut peer, &p1.agent_id)?;
    let p2 = wait_for_created(&mut peer, &mut lifecycle, "p2")?;
    eprintln!("provider-builtin retry E2E: P2 created; waiting for request 3");
    let request3 = fixture.recv_request()?;
    eprintln!("provider-builtin retry E2E: request 3 received; waiting for P2 terminal");
    assert_chat_request(&request3)?;
    assert_eq!(
        request3.body["response_format"]["json_schema"]["schema"]["type"],
        "integer"
    );
    assert_completed_p1_context(&request3)?;
    wait_for_finished(
        &mut peer,
        &mut lifecycle,
        &p2.agent_prompt_id,
        "P2 complete",
    )?;
    lifecycle.require_finished(&p2.agent_prompt_id)?;
    lifecycle.require_exact_totals(
        &p1.agent_prompt_id,
        &successor.agent_prompt_id,
        &p2.agent_prompt_id,
    )?;

    disconnect_ui(&mut peer)?;
    daemon.finish()?;
    let durable = DurableSnapshot::load(fixture.harness_state_dir(), &session_id())?;
    assert_durable_turns(
        &durable,
        &p1.agent_prompt_id,
        &successor.agent_prompt_id,
        &p2.agent_prompt_id,
    )?;
    fixture.finish()?;
    eprintln!("provider-builtin retry E2E: completed three-request script");
    Ok(())
}

/// Exercises Qwen's literal effort, reasoning stream, single and parallel tool
/// calls, raw argument replay, continuation, and usage-only terminal chunk
/// through the exact production provider executable.
#[test]
fn provider_builtin_qwen_text_tool_continuation_is_exact() -> Result<(), Box<dyn std::error::Error>>
{
    let Some(provider_bin) = provider_builtin_binary()? else {
        eprintln!(
            "skipping provider-builtin Qwen E2E: \
             set TAU_E2E_PROVIDER_BUILTIN_BIN to the exact candidate binary"
        );
        return Ok(());
    };
    let fixture = ProviderBuiltinFixture::new_qwen(
        "provider_builtin_qwen_text_tool_continuation_is_exact",
        provider_bin,
        DUMMY_TOOL,
    )?;
    let socket = fixture.socket_path();
    fixture.mark_daemon_started();
    let daemon = DaemonGuard::spawn(&fixture, &socket)?;
    let mut peer = connect_ui(&socket)?;
    let mut lifecycle = Lifecycle::default();

    create_qwen_prompt(&mut peer)?;
    let prompt = wait_for_created(&mut peer, &mut lifecycle, "qwen")?;
    let request1 = fixture.recv_request()?;
    assert_qwen_common_request(&request1)?;
    assert_one_user_turn(&request1, "exercise qwen tools", "user")?;

    let request2 = fixture.recv_request()?;
    assert_qwen_common_request(&request2)?;
    assert_qwen_round_two(&request1, &request2)?;

    let request3 = fixture.recv_request()?;
    assert_qwen_common_request(&request3)?;
    assert_qwen_round_three(&request1, &request3)?;
    let terminal_ids = wait_for_qwen_finished(&mut peer, &mut lifecycle)?;

    disconnect_ui(&mut peer)?;
    daemon.finish()?;
    let durable = DurableSnapshot::load(fixture.harness_state_dir(), &session_id())?;
    assert_durable_qwen_terminals(&durable, &prompt.agent_prompt_id, &terminal_ids)?;
    fixture.finish()?;
    Ok(())
}

/// Exercises llama.cpp's exact HTTP and SSE context-overflow identifier through
/// the production adapter and harness, proving a no-byte-cap full-prefix
/// rejection retreats once and the first successful summary resumes ordinary
/// inference immediately. The retreat drops an empty terminal node, so both
/// compact inputs contain the activation and the resumed context is
/// summary-only.
#[test]
fn provider_builtin_llama_cpp_overflow_retreats_then_resumes_after_first_success()
-> Result<(), Box<dyn std::error::Error>> {
    run_compaction_recovery(false)
}

/// The real adapter replays two grouped length attempts, discards them after
/// canonical capacity rejection, and publishes only an assembled fresh summary.
#[test]
fn provider_builtin_summary_length_continues_and_resets_on_capacity()
-> Result<(), Box<dyn std::error::Error>> {
    run_compaction_recovery(true)
}

/// Drive one closed production compaction script through the normal UI
/// boundary.
fn run_compaction_recovery(continue_summary: bool) -> Result<(), Box<dyn std::error::Error>> {
    let Some(provider_bin) = provider_builtin_binary()? else {
        eprintln!(
            "skipping provider-builtin compaction E2E: \
             set TAU_E2E_PROVIDER_BUILTIN_BIN to the exact candidate binary"
        );
        return Ok(());
    };
    let fixture = if continue_summary {
        ProviderBuiltinFixture::new_compaction_continuation(
            "provider_builtin_summary_length_continues_and_resets_on_capacity",
            provider_bin,
        )?
    } else {
        ProviderBuiltinFixture::new_compaction(
            "provider_builtin_llama_cpp_overflow_retreats_then_resumes_after_first_success",
            provider_bin,
        )?
    };
    let socket = fixture.socket_path();
    fixture.mark_daemon_started();
    let daemon = DaemonGuard::spawn(&fixture, &socket)?;
    let mut peer = connect_ui(&socket)?;
    let mut lifecycle = Lifecycle::default();

    peer.send(&HarnessInputMessage::emit(Event::UiCreateAgent(
        UiCreateAgent {
            response_schema: None,
            request_id: "provider-builtin-compaction-create".to_owned(),
            literal: false,
            session_id: session_id(),
            role: "provider-builtin-compaction".to_owned(),
            model_override: None,
            effort_override: None,
            metadata: Vec::new(),
            initial_prompt: Some("history A".to_owned()),
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: Some("compact-a".to_owned()),
            parent_agent: None,
            ephemeral: false,
        },
    )))?;
    let history_a = wait_for_created(&mut peer, &mut lifecycle, "compact-a")?;
    let request_a = fixture.recv_request()?;
    wait_for_finished(
        &mut peer,
        &mut lifecycle,
        &history_a.agent_prompt_id,
        "history A complete",
    )?;

    peer.send(&HarnessInputMessage::emit(Event::UiPromptSubmitted(
        UiPromptSubmitted {
            response_schema: None,
            delivery_delay: None,
            literal: false,
            session_id: session_id(),
            text: "history B".to_owned(),
            agent_id: history_a.agent_id.clone(),
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: Some("compact-b".to_owned()),
        },
    )))?;
    let history_b = wait_for_created(&mut peer, &mut lifecycle, "compact-b")?;
    let request_b = fixture.recv_request()?;
    wait_for_finished(
        &mut peer,
        &mut lifecycle,
        &history_b.agent_prompt_id,
        "history B complete",
    )?;

    peer.send(&HarnessInputMessage::emit(Event::UiPromptSubmitted(
        UiPromptSubmitted {
            response_schema: None,
            delivery_delay: None,
            literal: false,
            session_id: session_id(),
            text: "overflow activation".to_owned(),
            agent_id: history_a.agent_id.clone(),
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: Some("compact-overflow".to_owned()),
        },
    )))?;
    let _overflow = wait_for_created(&mut peer, &mut lifecycle, "compact-overflow")?;
    let overflow_request = fixture.recv_request()?;
    let full_compact = fixture.recv_request()?;
    if continue_summary {
        let first_continuation = fixture.recv_request()?;
        let second_continuation = fixture.recv_request()?;
        let messages = second_continuation.body["messages"]
            .as_array()
            .expect("messages");
        let tail = &messages[messages.len() - 4..];
        assert_eq!(tail[0]["content"], "discarded-draft-");
        assert_eq!(tail[0]["reasoning_content"], "discarded-thinking-one");
        assert_eq!(tail[2]["content"], "continued");
        assert_eq!(tail[2]["reasoning_content"], "discarded-thinking-two");
        // The first steer must replay byte-for-byte. Each new continuation
        // carries its own admission timestamp, even across whole seconds.
        assert_eq!(
            first_continuation.body["messages"]
                .as_array()
                .expect("messages")
                .last(),
            Some(&tail[1]),
        );
        for steer in [&tail[1], &tail[3]] {
            assert_eq!(steer["role"], "system");
            let content = steer["content"].as_str().expect("continuation steer");
            assert!(content.starts_with("<summary_continuation time=\""));
            assert!(content.contains(tau_proto::LOCAL_SUMMARY_CONTINUATION_INSTRUCTION));
        }
        assert!(serde_json::to_string(&first_continuation.body)?.contains("discarded-draft-"));
    }
    let smaller_compact = fixture.recv_request()?;
    if continue_summary {
        assert!(!serde_json::to_string(&smaller_compact.body)?.contains("discarded-"));
        let final_continuation = fixture.recv_request()?;
        let wire = serde_json::to_string(&final_continuation.body)?;
        assert!(wire.contains("fresh-thinking"));
        assert!(!wire.contains("discarded-"));
    }
    let resumed = fixture.recv_request()?;

    for request in [
        &request_a,
        &request_b,
        &overflow_request,
        &full_compact,
        &smaller_compact,
        &resumed,
    ] {
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/v1/chat/completions");
        assert_eq!(request.body["model"], "llama-compaction-model");
        assert_eq!(request.body["stream"], true);
    }
    let wire = |request: &CapturedChatRequest| {
        serde_json::to_string(&request.body["messages"]).expect("request messages JSON")
    };
    let overflow_wire = wire(&overflow_request);
    assert!(overflow_wire.contains("history A"));
    assert!(overflow_wire.contains("history B"));
    assert!(overflow_wire.contains("overflow activation"));

    let full_wire = wire(&full_compact);
    assert!(full_wire.contains("history A"));
    assert!(full_wire.contains("history B"));
    assert_eq!(full_wire.matches("overflow activation").count(), 1);
    assert!(full_wire.contains("Stop work and write only a concise continuation brief."));

    let smaller_wire = wire(&smaller_compact);
    assert!(smaller_wire.contains("history A"));
    assert!(smaller_wire.contains("history B"));
    assert!(smaller_wire.contains("history B complete"));
    assert_eq!(smaller_wire.matches("overflow activation").count(), 1);

    let resumed_wire = wire(&resumed);
    assert_eq!(resumed_wire.matches("summary A").count(), 1);
    assert!(!resumed_wire.contains("overflow activation"));
    assert!(!resumed_wire.contains("history A"));
    assert!(!resumed_wire.contains("history B"));
    assert!(!resumed_wire.contains("thinking"));
    assert!(!resumed_wire.contains("discarded-"));

    let recovery_prompt_id =
        wait_for_any_finished_text(&mut peer, &mut lifecycle, "recovered completion")?;

    disconnect_ui(&mut peer)?;
    daemon.finish()?;
    let durable = DurableSnapshot::load(fixture.harness_state_dir(), &session_id())?;
    assert_durable_recovered_completion(&durable, &recovery_prompt_id)?;
    fixture.finish()?;
    Ok(())
}

/// Receives one successful canonical provider terminal containing exact
/// assistant text, regardless of the harness-minted recovery prompt identity.
fn wait_for_any_finished_text(
    peer: &mut SocketPeer,
    lifecycle: &mut Lifecycle,
    expected_text: &str,
) -> Result<tau_proto::AgentPromptId, Box<dyn std::error::Error>> {
    loop {
        let event = recv_live(peer)?;
        reject_terminated(&event)?;
        lifecycle.record(&event);
        if let Event::ProviderResponseFinished(finished) = event
            && finished.stop_reason == tau_proto::ProviderStopReason::EndTurn
            && finished.error.is_none()
            && has_exact_assistant_text(&finished.output_items, expected_text)
        {
            return Ok(finished.agent_prompt_id);
        }
    }
}

/// Receives the two tool terminals and final Qwen terminal for one logical
/// harness prompt, checking reasoning and visible output at each phase.
fn wait_for_qwen_finished(
    peer: &mut SocketPeer,
    lifecycle: &mut Lifecycle,
) -> Result<[tau_proto::AgentPromptId; 3], Box<dyn std::error::Error>> {
    let mut terminals = 0;
    let mut terminal_ids = Vec::with_capacity(3);
    loop {
        let event = recv_live(peer)?;
        reject_terminated(&event)?;
        lifecycle.record(&event);
        let Event::ProviderResponseFinished(finished) = event else {
            continue;
        };
        assert!(finished.dispatch_to_first_semantic_us.is_some());
        terminals += 1;
        terminal_ids.push(finished.agent_prompt_id.clone());
        match terminals {
            1 => {
                assert_eq!(
                    finished.stop_reason,
                    tau_proto::ProviderStopReason::ToolCalls
                );
                assert!(contains_exact_assistant_text(
                    &finished.output_items,
                    "calling one\n"
                ));
                assert!(has_exact_reasoning_text(&finished.output_items, "plan one"));
            }
            2 => {
                assert_eq!(
                    finished.stop_reason,
                    tau_proto::ProviderStopReason::ToolCalls
                );
                assert!(has_exact_reasoning_text(
                    &finished.output_items,
                    "plan parallel"
                ));
            }
            3 => {
                assert_eq!(finished.stop_reason, tau_proto::ProviderStopReason::EndTurn);
                assert!(finished.error.is_none());
                assert!(contains_exact_assistant_text(
                    &finished.output_items,
                    "Qwen complete ✓"
                ));
                assert!(has_exact_reasoning_text(
                    &finished.output_items,
                    "final plan"
                ));
                let usage = finished
                    .usage
                    .as_ref()
                    .ok_or("Qwen terminal omitted usage")?;
                assert_eq!(usage.prompt_sent_tokens, 101);
                assert_eq!(usage.response_received_tokens, 17);
                return terminal_ids.try_into().map_err(|_| {
                    "Qwen fixture did not emit exactly three provider terminals".into()
                });
            }
            _ => unreachable!("the third Qwen terminal returns immediately"),
        }
    }
}

/// Finds one exact accumulated reasoning item.
fn has_exact_reasoning_text(items: &[tau_proto::ContextItem], expected: &str) -> bool {
    items.iter().any(
        |item| matches!(item, tau_proto::ContextItem::ReasoningText(text) if text.text == expected),
    )
}

/// Finds one exact assistant text item among reasoning and tool output.
fn contains_exact_assistant_text(items: &[tau_proto::ContextItem], expected: &str) -> bool {
    items.iter().any(|item| {
        matches!(
            item,
            tau_proto::ContextItem::Message(message)
                if message.role == tau_proto::ContextRole::Assistant
                    && matches!(
                        message.content.as_slice(),
                        [tau_proto::ContentPart::Text { text }] if text == expected
                    )
        )
    })
}

/// Sends the one Qwen compatibility prompt.
fn create_qwen_prompt(peer: &mut SocketPeer) -> Result<(), Box<dyn std::error::Error>> {
    peer.send(&HarnessInputMessage::emit(Event::UiCreateAgent(
        UiCreateAgent {
            response_schema: Some(Box::new(serde_json::json!({"type":"object"}))),
            request_id: "provider-builtin-qwen-create".to_owned(),
            literal: false,
            session_id: session_id(),
            role: "provider-builtin-qwen".to_owned(),
            model_override: None,
            effort_override: None,
            metadata: Vec::new(),
            initial_prompt: Some("exercise qwen tools".to_owned()),
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: Some("qwen".to_owned()),
            parent_agent: None,
            ephemeral: false,
        },
    )))?;
    Ok(())
}

/// Checks every fixed Qwen request field owned by profile lowering.
fn assert_qwen_common_request(
    request: &CapturedChatRequest,
) -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/v1/chat/completions");
    assert_eq!(request.body["stream"], true);
    assert!(request.body.get("response_format").is_none());
    assert_eq!(request.body["model"], "Qwen/Qwen3.8-27B");
    assert_eq!(request.body["reasoning_effort"], "xhigh");
    assert_eq!(request.body["stream_options"]["include_usage"], true);
    assert_eq!(
        request.body["chat_template_kwargs"],
        serde_json::json!({
            "enable_thinking": true,
            "preserve_thinking": true
        })
    );
    assert_eq!(request.body["temperature"], 1.0);
    assert_eq!(request.body["top_p"], 0.95);
    assert_eq!(request.body["top_k"], 20);
    assert_eq!(request.body["min_p"], 0.0);
    assert_eq!(request.body["presence_penalty"], 0.0);
    assert_eq!(request.body["repetition_penalty"], 1.0);
    assert_eq!(
        request.body["tools"][0]["function"]["name"],
        "restart_test_dummy"
    );
    Ok(())
}

/// Requires the complete ordered first-tool continuation transcript.
fn assert_qwen_round_two(
    initial: &CapturedChatRequest,
    continuation: &CapturedChatRequest,
) -> Result<(), Box<dyn std::error::Error>> {
    let initial_messages = initial.body["messages"]
        .as_array()
        .ok_or("initial Qwen messages are not an array")?;
    assert_eq!(initial_messages.len(), 3);
    let expected = serde_json::json!([
        initial_messages[0].clone(),
        {"role": "user", "content": "<user source=\"ui\">\nexercise qwen tools\n</user>"},
        {"role": "user", "content": discovery::expected_message()},
        {
            "role": "assistant",
            "content": "calling one\n",
            "reasoning_content": "plan one",
            "reasoning": "plan one",
            "tool_calls": [{
                "id": "qwen-call-1",
                "type": "function",
                "function": {
                    "name": "restart_test_dummy",
                    "arguments": " { } "
                }
            }]
        },
        {
            "role": "tool",
            "tool_call_id": "qwen-call-1",
            "content": "restart succeeded"
        }
    ]);
    assert_eq!(untimed_request_messages(continuation), expected);
    Ok(())
}

/// Requires the complete ordered parallel-tool continuation transcript.
fn assert_qwen_round_three(
    initial: &CapturedChatRequest,
    continuation: &CapturedChatRequest,
) -> Result<(), Box<dyn std::error::Error>> {
    let initial_messages = initial.body["messages"]
        .as_array()
        .ok_or("initial Qwen messages are not an array")?;
    assert_eq!(initial_messages.len(), 3);
    let expected = serde_json::json!([
        initial_messages[0].clone(),
        {"role": "user", "content": "<user source=\"ui\">\nexercise qwen tools\n</user>"},
        {"role": "user", "content": discovery::expected_message()},
        {
            "role": "assistant",
            "content": "calling one\n",
            "reasoning_content": "plan one",
            "reasoning": "plan one",
            "tool_calls": [{
                "id": "qwen-call-1",
                "type": "function",
                "function": {
                    "name": "restart_test_dummy",
                    "arguments": " { } "
                }
            }]
        },
        {
            "role": "tool",
            "tool_call_id": "qwen-call-1",
            "content": "restart succeeded"
        },
        {
            "role": "assistant",
            "content": null,
            "reasoning_content": "plan parallel",
            "reasoning": "plan parallel",
            "tool_calls": [
                {
                    "id": "qwen-call-2",
                    "type": "function",
                    "function": {
                        "name": "restart_test_dummy",
                        "arguments": "{}"
                    }
                },
                {
                    "id": "qwen-call-3",
                    "type": "function",
                    "function": {
                        "name": "restart_test_dummy",
                        "arguments": " {  } "
                    }
                }
            ]
        },
        {
            "role": "tool",
            "tool_call_id": "qwen-call-2",
            "content": "restart succeeded"
        },
        {
            "role": "tool",
            "tool_call_id": "qwen-call-3",
            "content": "restart succeeded"
        }
    ]);
    assert_eq!(untimed_request_messages(continuation), expected);
    Ok(())
}

/// Returns the only supported exact provider-builtin test executable path.
fn provider_builtin_binary() -> Result<Option<PathBuf>, Box<dyn std::error::Error>> {
    let Some(path) = std::env::var_os("TAU_E2E_PROVIDER_BUILTIN_BIN") else {
        return Ok(None);
    };
    let path = PathBuf::from(path);
    if !path.is_absolute() || !path.is_file() {
        return Err("TAU_E2E_PROVIDER_BUILTIN_BIN must name an absolute executable file".into());
    }
    Ok(Some(path))
}

/// Connects one observer UI and subscribes to the fixture's typed lifecycle
/// facts.
fn connect_ui(socket: &Path) -> Result<SocketPeer, Box<dyn std::error::Error>> {
    let deadline = Instant::now() + EVENT_WATCHDOG;
    let mut peer = connect_peer_until(
        socket,
        deadline,
        |path| SocketPeer::connect(path),
        Instant::now,
        thread::yield_now,
    )?;
    peer.send(&HarnessInputMessage::Hello(Hello {
        declaration_inspection: false,
        build_identity: None,
        protocol_version: tau_proto::PROTOCOL_VERSION,
        client_name: tau_proto::ExtensionName::parse("provider-builtin-retry-e2e")?,
        client_kind: ClientKind::Ui,
        expected_session_id: Some(session_id()),
        capabilities: Default::default(),
    }))?;
    let selectors: Vec<_> = [
        EventName::AGENT_PROMPT_CREATED,
        EventName::PROVIDER_PROMPT_SUBMITTED,
        EventName::PROVIDER_RESPONSE_UPDATED,
        EventName::PROVIDER_RESPONSE_FINISHED,
        EventName::PROVIDER_ATTEMPT_FAILED,
        EventName::AGENT_PROMPT_TERMINATED,
        EventName::UI_RETRY_PROMPT_RESULT,
    ]
    .into_iter()
    .map(EventSelector::Exact)
    .collect();
    peer.send(&HarnessInputMessage::Subscribe(Subscribe {
        historical_selectors: selectors.clone(),
        live_selectors: selectors,
    }))?;
    Ok(peer)
}

/// Connects one actual peer under an absolute deadline, retrying only startup
/// failures that occur before a connection is accepted.
fn connect_peer_until(
    socket: &Path,
    deadline: Instant,
    mut connect: impl FnMut(&Path) -> Result<SocketPeer, SocketTransportError>,
    mut now: impl FnMut() -> Instant,
    mut yield_after_failure: impl FnMut(),
) -> Result<SocketPeer, Box<dyn std::error::Error>> {
    let mut last_error = None;
    loop {
        if now() >= deadline {
            let detail = last_error.as_ref().map_or_else(
                || "no connection attempt completed".to_owned(),
                ToString::to_string,
            );
            return Err(format!(
                "timed out connecting to daemon socket {}: last error: {detail}",
                socket.display()
            )
            .into());
        }
        match connect(socket) {
            Ok(peer) => return Ok(peer),
            Err(error) if is_retryable_connect_error(&error) => {
                last_error = Some(error);
                yield_after_failure();
            }
            Err(error) => return Err(error.into()),
        }
    }
}

/// Reports whether a transport failure happened before connection acceptance
/// and can therefore be retried without discarding a successful peer.
fn is_retryable_connect_error(error: &SocketTransportError) -> bool {
    matches!(
        error,
        SocketTransportError::Connect { source, .. }
            if matches!(
                source.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            )
    )
}

/// Ensures a bound pathname cannot release startup until an actual connection
/// succeeds, and that the retained successful peer carries protocol traffic.
#[test]
fn ui_connect_retries_bound_socket_until_listening_and_retains_peer() {
    use std::io::BufReader;
    use std::os::fd::AsFd as _;
    use std::os::unix::net::UnixListener;
    use std::sync::mpsc;

    use rustix_v1::net::{AddressFamily, SocketAddrUnix, SocketType};

    let temp = tempfile::tempdir().expect("create socket directory");
    let socket = temp.path().join("daemon.sock");
    let raw_listener = rustix_v1::net::socket(AddressFamily::UNIX, SocketType::STREAM, None)
        .expect("create unlistening Unix socket");
    let address = SocketAddrUnix::new(&socket).expect("create Unix socket address");
    rustix_v1::net::bind(raw_listener.as_fd(), &address).expect("bind Unix socket pathname");

    let (refused_tx, refused_rx) = mpsc::sync_channel(0);
    let (listening_tx, listening_rx) = mpsc::sync_channel(0);
    let server = thread::spawn(move || {
        refused_rx
            .recv()
            .expect("client must observe refusal before listen");
        rustix_v1::net::listen(raw_listener.as_fd(), 1).expect("listen after observed refusal");
        listening_tx
            .send(())
            .expect("release retry after listener is ready");
        let listener = UnixListener::from(raw_listener);
        let (stream, _) = listener.accept().expect("accept retained client");
        let mut reader = tau_proto::HarnessInputReader::new(BufReader::new(stream));
        assert!(matches!(
            reader.read_message().expect("read retained-peer Hello"),
            Some(HarnessInputMessage::Hello(Hello {
                client_kind: ClientKind::Ui,
                ..
            }))
        ));
    });

    let mut refusal_release = Some((refused_tx, listening_rx));
    let mut peer = connect_peer_until(
        &socket,
        Instant::now() + Duration::from_secs(5),
        |path| {
            let result = SocketPeer::connect(path);
            if matches!(
                &result,
                Err(SocketTransportError::Connect { source, .. })
                    if source.kind() == io::ErrorKind::ConnectionRefused
            ) {
                let (refused_tx, listening_rx) = refusal_release
                    .take()
                    .expect("only the first refusal releases listen");
                refused_tx
                    .send(())
                    .expect("report bound-before-listen refusal");
                listening_rx
                    .recv()
                    .expect("listener must become ready before retry");
            }
            result
        },
        Instant::now,
        thread::yield_now,
    )
    .expect("retry must return the first successful peer");

    peer.send(&HarnessInputMessage::Hello(Hello {
        declaration_inspection: false,
        build_identity: None,
        protocol_version: tau_proto::PROTOCOL_VERSION,
        client_name: tau_proto::ExtensionName::parse("provider-builtin-connect-test")
            .expect("valid test client name"),
        client_kind: ClientKind::Ui,
        expected_session_id: None,
        capabilities: Default::default(),
    }))
    .expect("send traffic through retained peer");
    server.join().expect("join retained-peer server");
}

/// Ensures an initially absent socket is retried only after a real `NotFound`
/// result and returns the connection accepted by the subsequently bound
/// listener.
#[test]
fn ui_connect_retries_initially_absent_socket() {
    use std::os::unix::net::UnixListener;

    let temp = tempfile::tempdir().expect("create socket directory");
    let socket = temp.path().join("daemon.sock");
    let mut listener = None;
    let mut attempts = 0;
    let peer = connect_peer_until(
        &socket,
        Instant::now() + Duration::from_secs(5),
        |path| {
            attempts += 1;
            let result = SocketPeer::connect(path);
            if attempts == 1 {
                assert!(matches!(
                    &result,
                    Err(SocketTransportError::Connect { source, .. })
                        if source.kind() == io::ErrorKind::NotFound
                ));
                listener = Some(UnixListener::bind(path).expect("bind listener after absence"));
            }
            result
        },
        Instant::now,
        thread::yield_now,
    )
    .expect("absent socket must become connectable");

    assert_eq!(attempts, 2);
    listener
        .expect("listener created after first attempt")
        .accept()
        .expect("accept returned peer");
    drop(peer);
}

/// Ensures failures after connection establishment are never retried as daemon
/// startup transients.
#[test]
fn ui_connect_fails_nonretryable_transport_error_immediately() {
    let socket = Path::new("/nonretryable-provider-builtin.sock");
    let mut attempts = 0;
    let error = match connect_peer_until(
        socket,
        Instant::now() + Duration::from_secs(5),
        |_| {
            attempts += 1;
            Err(SocketTransportError::Clone {
                source: io::Error::other("injected clone failure"),
            })
        },
        Instant::now,
        || panic!("non-retryable errors must not yield"),
    ) {
        Ok(_) => panic!("clone failure must be terminal"),
        Err(error) => error,
    };

    assert_eq!(attempts, 1);
    assert!(error.to_string().contains("injected clone failure"));
}

/// Ensures deadline expiry reports both the socket path and the last retryable
/// connection failure without another connection attempt.
#[test]
fn ui_connect_deadline_reports_last_retryable_error() {
    let socket = Path::new("/expired-provider-builtin.sock");
    let start = Instant::now();
    let deadline = start + Duration::from_secs(1);
    let mut now_calls = 0;
    let mut attempts = 0;
    let error = match connect_peer_until(
        socket,
        deadline,
        |path| {
            attempts += 1;
            Err(SocketTransportError::Connect {
                path: path.to_owned(),
                source: io::Error::new(
                    io::ErrorKind::ConnectionRefused,
                    "injected startup refusal",
                ),
            })
        },
        || {
            now_calls += 1;
            if now_calls == 1 { start } else { deadline }
        },
        || {},
    ) {
        Ok(_) => panic!("expired deadline must fail"),
        Err(error) => error,
    };
    let diagnostic = error.to_string();

    assert_eq!(attempts, 1);
    assert!(diagnostic.contains("/expired-provider-builtin.sock"));
    assert!(diagnostic.contains("injected startup refusal"));
}

/// Sends the one initial durable user prompt.
fn create_p1(peer: &mut SocketPeer) -> Result<(), Box<dyn std::error::Error>> {
    peer.send(&HarnessInputMessage::emit(Event::UiCreateAgent(
        UiCreateAgent {
            response_schema: Some(Box::new(serde_json::json!({"type":"string"}))),
            request_id: "provider-builtin-retry-create".to_owned(),
            literal: false,
            session_id: session_id(),
            role: "provider-builtin-retry".to_owned(),
            model_override: None,
            effort_override: None,
            metadata: Vec::new(),
            initial_prompt: Some(P1.to_owned()),
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: Some("p1".to_owned()),
            parent_agent: None,
            ephemeral: false,
        },
    )))?;
    Ok(())
}

/// Sends P2 immediately after P1's accepted terminal.
fn submit_p2(
    peer: &mut SocketPeer,
    agent_id: &tau_proto::AgentId,
) -> Result<(), Box<dyn std::error::Error>> {
    peer.send(&HarnessInputMessage::emit(Event::UiPromptSubmitted(
        UiPromptSubmitted {
            response_schema: Some(Box::new(serde_json::json!({"type":"integer"}))),
            delivery_delay: None,
            literal: false,
            session_id: session_id(),
            text: P2.to_owned(),
            agent_id: agent_id.clone(),
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: Some("p2".to_owned()),
        },
    )))?;
    Ok(())
}

/// Receives the exact created prompt for one fixture correlation id.
fn wait_for_created(
    peer: &mut SocketPeer,
    lifecycle: &mut Lifecycle,
    ctx_id: &str,
) -> Result<tau_proto::AgentPromptCreated, Box<dyn std::error::Error>> {
    loop {
        let event = recv_live(peer)?;
        eprintln!(
            "provider-builtin retry E2E: observed live {} while waiting for {ctx_id} creation",
            event.name()
        );
        reject_terminated(&event)?;
        lifecycle.record(&event);
        if let Event::AgentPromptCreated(created) = event
            && created.ctx_id.as_deref() == Some(ctx_id)
        {
            return Ok(created);
        }
    }
}

/// Receives the newly materialized attempt reserved by the failed predecessor.
fn wait_for_retry_created(
    peer: &mut SocketPeer,
    lifecycle: &mut Lifecycle,
    failed: &tau_proto::AgentPromptCreated,
) -> Result<tau_proto::AgentPromptCreated, Box<dyn std::error::Error>> {
    loop {
        let event = recv_live(peer)?;
        reject_terminated(&event)?;
        lifecycle.record(&event);
        if let Event::AgentPromptCreated(created) = event
            && created.agent_id == failed.agent_id
            && created.agent_prompt_id != failed.agent_prompt_id
        {
            return Ok(created);
        }
    }
}

/// Receives the first typed retry update for P1.
fn wait_for_retry_update(
    peer: &mut SocketPeer,
    lifecycle: &mut Lifecycle,
    prompt_id: &tau_proto::AgentPromptId,
) -> Result<tau_proto::ProviderResponseUpdated, Box<dyn std::error::Error>> {
    loop {
        let event = recv_live(peer)?;
        reject_terminated(&event)?;
        lifecycle.record(&event);
        if let Event::ProviderResponseUpdated(update) = event
            && &update.agent_prompt_id == prompt_id
            && update
                .status
                .as_ref()
                .is_some_and(|status| status.retry.is_some())
        {
            return Ok(update);
        }
    }
}

/// Receives the harness-routed accepted result for the ordinary retry command.
fn wait_for_retry_accepted(
    peer: &mut SocketPeer,
    lifecycle: &mut Lifecycle,
) -> Result<(), Box<dyn std::error::Error>> {
    loop {
        let event = recv_live(peer)?;
        reject_terminated(&event)?;
        lifecycle.record(&event);
        if let Event::UiRetryPromptResult(result) = event
            && result.request_id.as_str() == "provider-builtin-retry"
        {
            if result.status != Some(RetryPromptStatus::Accepted) {
                return Err(format!("manual retry was not accepted: {result:?}").into());
            }
            return Ok(());
        }
    }
}

/// Receives one accepted canonical provider terminal with its expected text.
fn wait_for_finished(
    peer: &mut SocketPeer,
    lifecycle: &mut Lifecycle,
    prompt_id: &tau_proto::AgentPromptId,
    expected_text: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    loop {
        let event = recv_live(peer)?;
        reject_terminated(&event)?;
        lifecycle.record(&event);
        if let Event::ProviderResponseFinished(finished) = event
            && &finished.agent_prompt_id == prompt_id
        {
            if finished.stop_reason != tau_proto::ProviderStopReason::EndTurn
                || finished.error.is_some()
                || !has_exact_assistant_text(&finished.output_items, expected_text)
            {
                return Err(format!("unexpected provider terminal: {finished:?}").into());
            }
            return Ok(());
        }
    }
}

/// Rejects any canonical prompt termination because this acceptance has no
/// cancellation or failure-terminal branch.
fn reject_terminated(event: &Event) -> Result<(), Box<dyn std::error::Error>> {
    if let Event::AgentPromptTerminated(terminated) = event {
        return Err(format!("unexpected prompt termination: {terminated:?}").into());
    }
    Ok(())
}

/// Rejects a terminal already queued before the ordinary retry command can
/// causally release the parked prompt.
fn require_no_terminal_ready(
    peer: &mut SocketPeer,
    lifecycle: &mut Lifecycle,
) -> Result<(), Box<dyn std::error::Error>> {
    loop {
        match peer.recv_timeout(Duration::ZERO)? {
            SocketReceive::Message {
                message: HarnessOutputMessage::Deliver(delivery),
            } => {
                let (event, replay, _) = delivery.into_parts();
                if replay {
                    return Err(
                        format!("pre-retry lifecycle event arrived as replay: {event:?}").into(),
                    );
                }
                reject_terminated(&event)?;
                if matches!(event, Event::ProviderResponseFinished(_)) {
                    return Err(
                        format!("unexpected terminal before manual retry: {event:?}").into(),
                    );
                }
                lifecycle.record(&event);
            }
            SocketReceive::Message {
                message: HarnessOutputMessage::Disconnect(disconnect),
            } => {
                return Err(disconnect
                    .reason
                    .unwrap_or_else(|| "daemon disconnected".to_owned())
                    .into());
            }
            SocketReceive::Message { .. } => {}
            SocketReceive::Timeout => return Ok(()),
            SocketReceive::Closed => return Err("daemon socket closed".into()),
        }
    }
}

/// Receives one live event through the test's only socket watchdog.
fn recv_live(peer: &mut SocketPeer) -> Result<Event, Box<dyn std::error::Error>> {
    let deadline = Instant::now() + EVENT_WATCHDOG;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match peer.recv_timeout(remaining)? {
            SocketReceive::Message {
                message: HarnessOutputMessage::Deliver(delivery),
            } => {
                let (event, replay, _) = delivery.into_parts();
                if replay {
                    return Err(
                        format!("retry lifecycle event arrived as replay: {event:?}").into(),
                    );
                }
                return Ok(event);
            }
            SocketReceive::Message {
                message: HarnessOutputMessage::Disconnect(disconnect),
            } => {
                return Err(disconnect
                    .reason
                    .unwrap_or_else(|| "daemon disconnected".to_owned())
                    .into());
            }
            SocketReceive::Message { .. } => {}
            SocketReceive::Timeout => return Err("timed out waiting for live retry event".into()),
            SocketReceive::Closed => return Err("daemon socket closed".into()),
        }
    }
}

/// Sends the expected clean UI disconnect.
fn disconnect_ui(peer: &mut SocketPeer) -> Result<(), Box<dyn std::error::Error>> {
    peer.send(&HarnessInputMessage::Disconnect(tau_proto::Disconnect {
        reason: Some("provider-builtin retry test complete".to_owned()),
    }))?;
    Ok(())
}

/// Requires the exact Chat Completions route and model.
fn assert_chat_request(request: &CapturedChatRequest) -> Result<(), Box<dyn std::error::Error>> {
    if request.method != "POST"
        || request.path != "/v1/chat/completions"
        || request.body["model"] != "retry-model"
        || request.body["stream"] != true
    {
        return Err(format!("unexpected Chat Completions request: {request:?}").into());
    }
    Ok(())
}

/// Compare stable fixture content without erasing timestamps from the capture.
/// Assistant and tool payloads remain byte-exact, including literal markup.
fn untimed_request_messages(request: &CapturedChatRequest) -> serde_json::Value {
    let mut messages = request.body["messages"].clone();
    if let Some(messages) = messages.as_array_mut() {
        for message in messages {
            if matches!(
                message["role"].as_str(),
                Some("user" | "system" | "developer")
            ) && let Some(text) = message["content"].as_str()
            {
                message["content"] =
                    tau_e2e_tests::context_presentation::without_envelope_time(text)
                        .into_owned()
                        .into();
            }
        }
    }
    messages
}

/// Requires exactly the task followed by built-in discovery at the adapter's
/// expected wire role (System normally, User for Qwen's scoped fallback).
fn assert_one_user_turn(
    request: &CapturedChatRequest,
    expected_prompt: &str,
    discovery_wire_role: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let untimed = untimed_request_messages(request);
    let messages = untimed
        .as_array()
        .ok_or("Chat Completions request omitted messages")?;
    let expected_content = format!("<user source=\"ui\">\n{expected_prompt}\n</user>");
    if messages.len() != 3
        || messages[0]["role"] != "system"
        || messages[1]["role"] != "user"
        || messages[1]["content"] != expected_content
        || messages[2]["role"] != discovery_wire_role
        || messages[2]["content"] != discovery::expected_message()
    {
        return Err(format!("unexpected upstream messages: {messages:?}").into());
    }
    Ok(())
}

/// Requires P2 to carry the exact completed P1 context once and in order.
fn assert_completed_p1_context(
    request: &CapturedChatRequest,
) -> Result<(), Box<dyn std::error::Error>> {
    let untimed = untimed_request_messages(request);
    let messages = untimed
        .as_array()
        .ok_or("Chat Completions request omitted messages")?;
    let conversational = messages
        .iter()
        .skip(1)
        .map(|message| Some((message["role"].as_str()?, message["content"].as_str()?)))
        .collect::<Option<Vec<_>>>()
        .ok_or("Chat Completions conversational message was not text")?;
    let discovery = discovery::expected_message();
    let expected = [
        ("user", "<user source=\"ui\">\nfirst retry prompt\n</user>"),
        ("system", discovery.as_str()),
        ("assistant", "P1 complete"),
        ("user", "<user source=\"ui\">\nlater prompt\n</user>"),
    ];
    if conversational != expected {
        return Err(
            format!("unexpected upstream conversational context: {conversational:?}").into(),
        );
    }
    Ok(())
}

/// Validates durable canonical turn ownership after graceful teardown.
fn assert_durable_turns(
    durable: &DurableSnapshot,
    failed_prompt: &tau_proto::AgentPromptId,
    p1: &tau_proto::AgentPromptId,
    p2: &tau_proto::AgentPromptId,
) -> Result<(), Box<dyn std::error::Error>> {
    let failures = durable
        .agent_events
        .iter()
        .filter_map(|record| match &record.event {
            Event::ProviderAttemptFailed(failed) => Some(failed),
            _ => None,
        })
        .collect::<Vec<_>>();
    if failures.len() != 1
        || failures[0].agent_prompt_id != *failed_prompt
        || failures[0].retry.successor_agent_prompt_id != *p1
    {
        return Err(format!("unexpected durable failure/successor ownership: {failures:?}").into());
    }
    let finished = durable
        .agent_events
        .iter()
        .filter_map(|record| match &record.event {
            Event::ProviderResponseFinished(value) => Some(value),
            _ => None,
        })
        .collect::<Vec<_>>();
    let durable_prompts = durable
        .agent_events
        .iter()
        .filter_map(|record| match &record.event {
            Event::AgentPromptSubmitted(value) => Some(value),
            _ => None,
        })
        .collect::<Vec<_>>();
    let retry_updates = durable
        .agent_events
        .iter()
        .filter(|record| matches!(record.event, Event::ProviderResponseUpdated(_)))
        .count();
    let terminated = durable
        .agent_events
        .iter()
        .filter_map(|record| match &record.event {
            Event::AgentPromptTerminated(value) => Some(value),
            _ => None,
        })
        .collect::<Vec<_>>();
    if durable_prompts.len() != 2
        || durable_prompts[0].text != P1
        || durable_prompts[1].text != P2
        || finished.len() != 2
        || finished[0].agent_prompt_id != *p1
        || finished[1].agent_prompt_id != *p2
        || !has_exact_assistant_text(&finished[0].output_items, "P1 complete")
        || !has_exact_assistant_text(&finished[1].output_items, "P2 complete")
        || retry_updates != 0
        || !terminated.is_empty()
    {
        return Err(format!(
            "unexpected durable retry journal: prompts={durable_prompts:?}, finished={finished:?}, \
             retry_updates={retry_updates}, terminated={terminated:?}"
        )
        .into());
    }
    Ok(())
}

/// Minimal durable terminal projection used by the finite script oracles.
#[derive(Debug)]
struct DurableTerminalFact {
    /// Prompt identity owning the canonical terminal.
    prompt_id: tau_proto::AgentPromptId,
    /// Canonical provider stop reason.
    stop_reason: tau_proto::ProviderStopReason,
    /// Whether the canonical terminal reports no provider/runtime error.
    successful: bool,
    /// Whether this is the successful exact compaction-recovery completion.
    recovered_completion: bool,
}

/// Projects every durable canonical provider terminal in journal order.
fn durable_terminal_facts(durable: &DurableSnapshot) -> Vec<DurableTerminalFact> {
    durable
        .agent_events
        .iter()
        .filter_map(|record| match &record.event {
            Event::ProviderResponseFinished(finished) => Some(DurableTerminalFact {
                prompt_id: finished.agent_prompt_id.clone(),
                stop_reason: finished.stop_reason,
                successful: finished.error.is_none(),
                recovered_completion: finished.error.is_none()
                    && finished.stop_reason == tau_proto::ProviderStopReason::EndTurn
                    && has_exact_assistant_text(&finished.output_items, "recovered completion"),
            }),
            _ => None,
        })
        .collect()
}

/// Requires the Qwen script's complete durable terminal sequence and ownership.
fn assert_durable_qwen_terminals(
    durable: &DurableSnapshot,
    initial_prompt_id: &tau_proto::AgentPromptId,
    live_terminal_ids: &[tau_proto::AgentPromptId; 3],
) -> Result<(), Box<dyn std::error::Error>> {
    assert_qwen_terminal_facts(
        &durable_terminal_facts(durable),
        initial_prompt_id,
        live_terminal_ids,
    )
}

/// Checks the Qwen terminal sequence without depending on snapshot
/// construction.
fn assert_qwen_terminal_facts(
    terminals: &[DurableTerminalFact],
    initial_prompt_id: &tau_proto::AgentPromptId,
    live_terminal_ids: &[tau_proto::AgentPromptId; 3],
) -> Result<(), Box<dyn std::error::Error>> {
    let identities_are_exact = live_terminal_ids[0] == *initial_prompt_id
        && live_terminal_ids[0] != live_terminal_ids[1]
        && live_terminal_ids[0] != live_terminal_ids[2]
        && live_terminal_ids[1] != live_terminal_ids[2];
    let expected_stops = [
        tau_proto::ProviderStopReason::ToolCalls,
        tau_proto::ProviderStopReason::ToolCalls,
        tau_proto::ProviderStopReason::EndTurn,
    ];
    let durable_sequence_is_exact = terminals.len() == 3
        && terminals
            .iter()
            .zip(live_terminal_ids.iter().zip(expected_stops))
            .all(|(terminal, (expected_id, expected_stop))| {
                terminal.prompt_id == *expected_id
                    && terminal.stop_reason == expected_stop
                    && terminal.successful
            });
    if !identities_are_exact || !durable_sequence_is_exact {
        return Err(format!(
            "unexpected durable Qwen terminals: initial={initial_prompt_id}, \
             live_ids={live_terminal_ids:?}, durable={terminals:?}"
        )
        .into());
    }
    Ok(())
}

/// Requires one terminal for the captured recovery identity and one successful
/// exact recovered-completion terminal across the durable snapshot.
fn assert_durable_recovered_completion(
    durable: &DurableSnapshot,
    recovery_prompt_id: &tau_proto::AgentPromptId,
) -> Result<(), Box<dyn std::error::Error>> {
    assert_recovered_completion_facts(&durable_terminal_facts(durable), recovery_prompt_id)
}

/// Checks the narrow recovered-completion cardinalities without freezing the
/// compaction script's intermediate terminal matrix.
fn assert_recovered_completion_facts(
    terminals: &[DurableTerminalFact],
    recovery_prompt_id: &tau_proto::AgentPromptId,
) -> Result<(), Box<dyn std::error::Error>> {
    let identity_terminals = terminals
        .iter()
        .filter(|terminal| terminal.prompt_id == *recovery_prompt_id)
        .collect::<Vec<_>>();
    let recovered = terminals
        .iter()
        .filter(|terminal| terminal.recovered_completion)
        .collect::<Vec<_>>();
    if !matches!(identity_terminals.as_slice(), [terminal] if terminal.recovered_completion)
        || !matches!(recovered.as_slice(), [terminal] if terminal.prompt_id == *recovery_prompt_id)
    {
        return Err(format!(
            "unexpected durable recovery terminals for {recovery_prompt_id}: {terminals:?}"
        )
        .into());
    }
    Ok(())
}

/// Ensures an appended fourth durable Qwen terminal fails the finite script
/// oracle rather than escaping after the live waiter returns.
#[test]
fn qwen_durable_oracle_rejects_appended_fourth_terminal() {
    let initial = tau_proto::AgentPromptId::parse("qwen-initial").expect("valid prompt id");
    let continuation_one =
        tau_proto::AgentPromptId::parse("qwen-continuation-one").expect("valid prompt id");
    let continuation_two =
        tau_proto::AgentPromptId::parse("qwen-continuation-two").expect("valid prompt id");
    let live_ids = [
        initial.clone(),
        continuation_one.clone(),
        continuation_two.clone(),
    ];
    let mut terminals = vec![
        terminal_fact(
            initial.clone(),
            tau_proto::ProviderStopReason::ToolCalls,
            false,
        ),
        terminal_fact(
            continuation_one,
            tau_proto::ProviderStopReason::ToolCalls,
            false,
        ),
        terminal_fact(
            continuation_two.clone(),
            tau_proto::ProviderStopReason::EndTurn,
            false,
        ),
    ];
    assert_qwen_terminal_facts(&terminals, &initial, &live_ids)
        .expect("the exact three-terminal sequence must pass");

    terminals.push(terminal_fact(
        continuation_two,
        tau_proto::ProviderStopReason::EndTurn,
        false,
    ));
    assert!(
        assert_qwen_terminal_facts(&terminals, &initial, &live_ids).is_err(),
        "a fourth durable Qwen terminal must fail the oracle"
    );
}

/// Ensures duplicate durable recovered-completion terminals fail even when the
/// live waiter captured the expected recovery identity.
#[test]
fn compaction_durable_oracle_rejects_duplicate_recovered_completion() {
    let recovery = tau_proto::AgentPromptId::parse("compaction-recovery").expect("valid prompt id");
    let mut terminals = vec![terminal_fact(
        recovery.clone(),
        tau_proto::ProviderStopReason::EndTurn,
        true,
    )];
    assert_recovered_completion_facts(&terminals, &recovery)
        .expect("one recovered completion must pass");

    terminals.push(terminal_fact(
        recovery.clone(),
        tau_proto::ProviderStopReason::EndTurn,
        true,
    ));
    assert!(
        assert_recovered_completion_facts(&terminals, &recovery).is_err(),
        "a duplicate recovered completion must fail the oracle"
    );
}

/// Builds one synthetic terminal projection for negative oracle tests.
fn terminal_fact(
    prompt_id: tau_proto::AgentPromptId,
    stop_reason: tau_proto::ProviderStopReason,
    recovered_completion: bool,
) -> DurableTerminalFact {
    DurableTerminalFact {
        prompt_id,
        stop_reason,
        successful: true,
        recovered_completion,
    }
}

/// Requires the complete terminal output to be one exact assistant text
/// message.
fn has_exact_assistant_text(items: &[tau_proto::ContextItem], expected_text: &str) -> bool {
    matches!(
        items,
        [tau_proto::ContextItem::Message(message)]
            if matches!(
                message.content.as_slice(),
                [tau_proto::ContentPart::Text { text }] if text == expected_text
            )
                && message.role == tau_proto::ContextRole::Assistant
                && message.phase.is_none()
                && message.responses_raw_json.is_none()
    )
}

/// Returns the fixture's fixed durable session identity.
fn session_id() -> tau_proto::SessionId {
    PROVIDER_BUILTIN_SESSION
        .parse()
        .expect("known fixture session id is valid")
}
