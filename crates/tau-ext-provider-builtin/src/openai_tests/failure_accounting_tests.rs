use std::io::BufRead;

use tau_provider::cache_diagnostic::CacheDiagnostics;

use super::*;

enum PublicFailure {
    Stream(Vec<serde_json::Value>),
    Unavailable(serde_json::Value),
}

/// Drive real public adapters through the finite wire handshake. Only the test
/// admits successors; every provider request must replay without a failed ID.
fn run_public_failure_accounting(
    transport: Option<tau_provider_responses::Transport>,
    attempts: Vec<PublicFailure>,
) -> Vec<tau_proto::ProviderAttemptFailedReport> {
    let count = attempts.len();
    let listener = path_std_net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("address");
    let server = thread::spawn(move || {
        for attempt in attempts {
            let (mut socket, _) = listener.accept().expect("accept");
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("timeout");
            if transport == Some(tau_provider_responses::Transport::Websocket) {
                let PublicFailure::Stream(events) = attempt else {
                    panic!("expected websocket frames");
                };
                let mut socket = tungstenite::accept(socket).expect("upgrade");
                let tungstenite::Message::Text(request) = socket.read().expect("request") else {
                    panic!("response.create");
                };
                let request: serde_json::Value = serde_json::from_str(&request).expect("JSON");
                assert!(request.get("previous_response_id").is_none());
                for event in events {
                    socket
                        .send(tungstenite::Message::Text(event.to_string().into()))
                        .expect("event");
                }
            } else {
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    socket.read_exact(&mut byte).expect("header");
                    head.push(byte[0]);
                    assert!(head.len() < 16_384);
                }
                let head = String::from_utf8(head).expect("header UTF-8");
                let length = head
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().expect("length"))
                    })
                    .expect("request length");
                let mut body = vec![0; length];
                socket.read_exact(&mut body).expect("request body");
                let request: serde_json::Value = serde_json::from_slice(&body).expect("JSON");
                assert!(request.get("previous_response_id").is_none());
                if transport.is_none() {
                    assert_eq!(request["stream_options"]["include_usage"], true);
                }
                let events = match attempt {
                    PublicFailure::Stream(events) => events,
                    PublicFailure::Unavailable(error) => {
                        let body = error.to_string();
                        write!(socket,
                            "HTTP/1.1 503 Service Unavailable\r\nRetry-After: 30\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()).expect("HTTP error");
                        continue;
                    }
                };
                let body = events
                    .iter()
                    .map(|event| format!("data: {event}\n\n"))
                    .collect::<String>();
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                )
                .expect("SSE");
            }
        }
    });
    let mut profiles = profiles_with_chatgpt_auth(chatgpt_auth());
    let profile = match transport {
        Some(transport) => BuiltinProviderProfile::Responses(ResponsesProvider {
            cache_diagnostics: CacheDiagnostics::Off,
            base_url: format!("http://{address}"),
            api_key: "test-key".to_owned(),
            transport,
            models: vec![
                serde_json::from_value(serde_json::json!({"id":"accounting-model"}))
                    .expect("model"),
            ],
            ..Default::default()
        }),
        None => BuiltinProviderProfile::ChatCompletions(ChatCompletionsProvider {
            cache_diagnostics: CacheDiagnostics::Off,
            base_url: format!("http://{address}"),
            api_key: "test-key".to_owned(),
            models: vec![chat_model("accounting-model")],
            compat: crate::chat_completions::ChatCompletionsCompat {
                stream_options: true,
                ..Default::default()
            },
            ..Default::default()
        }),
    };
    profiles
        .providers
        .insert(ProviderName::new("accounting"), profile);
    let mut runtime =
        finite_attempt::FiniteProvider::start(profiles, 1, production_prompt_executor());
    let mut created = prompt();
    created.model = model_id("accounting", "accounting-model");
    let episode = created.agent_prompt_id.clone();
    let mut failures = Vec::new();
    for ordinal in 1..=count {
        let previous = created.agent_prompt_id.clone();
        created.agent_prompt_id = format!("public-accounting-{ordinal}").parse().expect("ID");
        let mode = if ordinal == 1 {
            tau_proto::ProviderAttemptPreparationMode::Initial
        } else {
            tau_proto::ProviderAttemptPreparationMode::Automatic {
                previous_agent_prompt_id: previous,
            }
        };
        let request = runtime.prepare(&created, episode.clone(), ordinal as u32, mode);
        runtime.execute(&request, created.clone());
        let Event::ProviderAttemptFailedReported(failure) =
            runtime.await_outcome(&created.agent_prompt_id)
        else {
            panic!("finite retryable failure");
        };
        assert!(failure.backend.is_some(), "attempt crossed egress");
        assert!(failure.ws_pool_delta.is_none(), "no measured public pool");
        failures.push(failure);
    }
    runtime.finish();
    server.join().expect("server");
    failures
}

/// Failed envelopes retain usage and diagnostic IDs over both public
/// transports; a later attempt cannot inherit either scalar or acquire chaining
/// authority.
#[test]
fn public_responses_failed_attempt_accounting_is_response_local() {
    for transport in [
        tau_provider_responses::Transport::Sse,
        tau_provider_responses::Transport::Websocket,
    ] {
        let failures = run_public_failure_accounting(
            Some(transport),
            vec![
                PublicFailure::Stream(vec![
                    serde_json::json!({"type":"response.failed","response":{
                        "id":"public-failed","error":{"code":"server_error"},
                        "usage":{"input_tokens":37,"output_tokens":5}
                    }}),
                ]),
                PublicFailure::Stream(vec![
                    serde_json::json!({"type":"response.failed","response":{
                        "error":{"code":"server_error"}
                    }}),
                ]),
            ],
        );
        let usage = failures[0].usage.as_ref().expect("observed usage");
        assert_eq!(
            (usage.prompt_sent_tokens, usage.response_received_tokens),
            (37, 5)
        );
        assert_eq!(
            failures[0].provider_response_id.as_deref(),
            Some("public-failed")
        );
        assert!(failures[1].usage.is_none());
        assert!(failures[1].provider_response_id.is_none());
    }
}

/// Generation failures retain usage without leaking reasoning, treating a
/// generic server error as a generation failure, or inferring missing counts.
#[test]
fn incomplete_thinking_preserves_failed_usage_and_overrides_server_error() {
    use serde_json::json;
    let error = json!({"code":"incomplete_thinking","type":"server_error","message":"private"});
    let usage = json!({"prompt_tokens":41,"completion_tokens":12716});
    let failures = run_public_failure_accounting(
        None,
        vec![
            PublicFailure::Stream(vec![
                json!({"choices":[{"delta":{"reasoning_content":"private"}}]}),
                json!({"id":"failed-chat","choices":[],"usage":usage}),
                json!({"error":error}),
            ]),
            PublicFailure::Unavailable(json!({"error":error,"usage":usage})),
            PublicFailure::Stream(vec![
                json!({"error":{"code":"server_error","message":"incomplete_thinking"}}),
            ]),
        ],
    );
    for failure in &failures[..2] {
        assert!(failure.incomplete_thinking);
        assert_eq!(failure.category, tau_proto::ProviderRetryCategory::Unknown);
        assert_eq!(failure.error, None);
        assert_eq!(
            failure
                .usage
                .as_ref()
                .expect("reported usage")
                .response_received_tokens,
            12716
        );
    }
    assert_eq!(
        failures[0].provider_response_id.as_deref(),
        Some("failed-chat")
    );
    assert!(!failures[2].incomplete_thinking);
    assert_eq!(
        failures[2].category,
        tau_proto::ProviderRetryCategory::Overload
    );
    assert!(failures[2].usage.is_none());

    let failures = run_public_failure_accounting(
        Some(tau_provider_responses::Transport::Sse),
        vec![
            PublicFailure::Stream(vec![json!({"type":"response.failed","response":{
                "id":"failed","error":{"code":"incomplete_thinking"},
                "usage":{"input_tokens":41,"output_tokens":12196}
            }})]),
            PublicFailure::Stream(vec![
                json!({"type":"error","code":"incomplete_thinking","error":{"code":"incomplete_thinking"}}),
            ]),
            PublicFailure::Unavailable(json!({"error":error})),
        ],
    );
    assert!(failures.iter().all(|f| f.incomplete_thinking));
    assert_eq!(
        failures[0]
            .usage
            .as_ref()
            .expect("reported usage")
            .response_received_tokens,
        12196
    );
    assert!(failures[1..].iter().all(|f| f.usage.is_none()));
}

/// Preserve admission facts without copying prose, changing delay authority,
/// or carrying a diagnosis over to the next attempt.
#[test]
fn chat_gpu_memory_busy_reaches_retry_reports_over_http_and_sse() {
    let error = serde_json::json!({"error":{
        "type":"server_error","code":"gpu_vram_busy","message":"private canary",
        "memory_kind":"vram","free_mib":31232,"required_mib":31932,"headroom_mib":768,
        "other_vram_mib":1391,"limit_mib":1024
    }});
    let failures = run_public_failure_accounting(
        None,
        vec![
            PublicFailure::Unavailable(error),
            PublicFailure::Stream(vec![serde_json::json!({"error":{
                "code":"gpu_vram_busy","type":"server_error","message":"private canary",
                "memory_kind":"visible_vram","free_mib":100,"required_mib":200
            }})]),
            PublicFailure::Unavailable(serde_json::json!({"error":{
                "code":"gpu_vram_busy","message":"private canary","memory_kind":"private canary",
                "other_vram_mib":"private canary","limit_mib":99,"free_mib":20,"required_mib":30
            }})),
            PublicFailure::Unavailable(serde_json::json!({"error":{
                "code":"unknown","message":"gpu_vram_busy","other_vram_mib":50,"limit_mib":10
            }})),
        ],
    );
    assert!(
        failures
            .iter()
            .all(|f| f.category == tau_proto::ProviderRetryCategory::Overload)
    );
    assert_eq!(failures[0].retry_after_millis, Some(30_000));
    assert_eq!(
        failures[0].error.as_deref(),
        Some(
            "GPU memory busy: other workloads use 1391 MiB of VRAM (limit 1024 MiB); 31232 MiB VRAM free, 31932 MiB required (including 768 MiB headroom)"
        )
    );
    assert_eq!(
        failures[1].error.as_deref(),
        Some("GPU memory busy: 100 MiB visible VRAM free, 200 MiB required")
    );
    assert_eq!(failures[2].error.as_deref(), Some("GPU memory busy"));
    assert_eq!(failures[3].error, None);
}

/// Usage-only and combined usage/error frames cannot depend on semantic display
/// callbacks or optional diagnostics; absent successor usage remains unknown.
#[test]
fn chat_failed_attempt_accounting_survives_usage_only_and_error_frames() {
    let failure = serde_json::json!({"error":{"code":"server_error"}});
    let failures = run_public_failure_accounting(
        None,
        vec![
            vec![
                serde_json::json!({"id":"chat-usage","choices":[],
                    "usage":{"prompt_tokens":41,"completion_tokens":7}}),
                failure.clone(),
            ],
            vec![serde_json::json!({"id":"chat-combined",
                "usage":{"prompt_tokens":13,"completion_tokens":2},
                "error":{"code":"server_error"}})],
            vec![
                serde_json::json!({"usage":{"prompt_tokens":99,"completion_tokens":99}}),
                serde_json::json!({"usage":null}),
                failure.clone(),
            ],
            vec![failure],
        ]
        .into_iter()
        .map(PublicFailure::Stream)
        .collect(),
    );
    for (index, input, output, id) in [(0, 41, 7, "chat-usage"), (1, 13, 2, "chat-combined")] {
        let usage = failures[index].usage.as_ref().expect("observed usage");
        assert_eq!(
            (usage.prompt_sent_tokens, usage.response_received_tokens),
            (input, output)
        );
        assert_eq!(failures[index].provider_response_id.as_deref(), Some(id));
    }
    for failure in &failures[2..] {
        assert!(failure.usage.is_none());
        assert!(failure.provider_response_id.is_none());
    }
}

/// Runs real Codex workers through explicit finite-attempt admission. Every
/// retry is a distinct caller-authorized materialization, not provider policy.
fn run_failure_accounting(
    operation: tau_proto::PromptOperation,
    events: Vec<serde_json::Value>,
) -> Vec<Event> {
    run_codex_failures(
        operation,
        events.into_iter().map(|event| vec![event]).collect(),
        None,
    )
    .0
}

/// An empty stream rejects the upgrade before dispatch.
fn run_codex_failures(
    operation: tau_proto::PromptOperation,
    streams: Vec<Vec<serde_json::Value>>,
    prior: Option<ProviderBackend>,
) -> (Vec<Event>, Vec<HarnessInputMessage>) {
    let expected_attempts = streams.len();
    let listener = path_std_net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("address");
    let server = thread::spawn(move || {
        for events in streams {
            let (socket, _) = listener.accept().expect("accept");
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("timeout");
            if events.is_empty() {
                let mut socket = BufReader::new(socket);
                let mut line = String::new();
                while socket.read_line(&mut line).expect("header") > 2 {
                    line.clear();
                }
                socket.get_mut().write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").expect("reject");
                continue;
            }
            let mut socket = tungstenite::accept(socket).expect("upgrade");
            let tungstenite::Message::Text(request) = socket.read().expect("request") else {
                panic!("response.create");
            };
            let request: serde_json::Value = serde_json::from_str(&request).expect("JSON");
            assert_eq!(request["type"], "response.create");
            assert!(
                request.get("previous_response_id").is_none(),
                "failed IDs cannot chain"
            );
            for event in events {
                socket
                    .send(tungstenite::Message::Text(event.to_string().into()))
                    .expect("failure");
            }
        }
    });
    let mut created = prompt();
    created.operation = operation;
    if operation == tau_proto::PromptOperation::StandaloneCompaction {
        created
            .context
            .blocks
            .push(tau_proto::ContextBlock::UserInput(
                tau_proto::UserInputBlock {
                    items: vec![ContextItem::CompactionTrigger],
                },
            ));
    }
    let attempts = Arc::new(AtomicUsize::new(0));
    let executor_attempts = Arc::clone(&attempts);
    let executor: PromptExecutor = Arc::new(move |mut execution| {
        if prior.is_some() {
            execution.job.observed_backend.clone_from(&prior);
        }
        executor_attempts.fetch_add(1, Ordering::SeqCst);
        let PromptBackend::Responses(config) = &mut execution.job.backend else {
            panic!("Codex route");
        };
        *config = config
            .clone()
            .with_test_base_url(format!("http://{address}/backend-api"));
        production_prompt_executor()(execution);
    });
    let profiles = profiles_with_chatgpt_auth(chatgpt_auth());
    let mut runtime = finite_attempt::FiniteProvider::start(profiles, 1, executor);
    let episode = created.agent_prompt_id.clone();
    let mut outcomes = Vec::new();
    for ordinal in 1..=expected_attempts {
        let previous = created.agent_prompt_id.clone();
        created.agent_prompt_id = format!("sp-{ordinal}").parse().expect("attempt ID");
        let mode = if ordinal == 1 {
            tau_proto::ProviderAttemptPreparationMode::Initial
        } else {
            assert!(matches!(
                outcomes.last(),
                Some(Event::ProviderAttemptFailedReported(_))
            ));
            tau_proto::ProviderAttemptPreparationMode::Automatic {
                previous_agent_prompt_id: previous,
            }
        };
        let request = runtime.prepare(&created, episode.clone(), ordinal as u32, mode);
        runtime.execute(&request, created.clone());
        outcomes.push(runtime.await_outcome(&created.agent_prompt_id));
    }
    let frames = runtime.finish();
    server.join().expect("server join");
    assert_eq!(attempts.load(Ordering::SeqCst), expected_attempts);
    assert_eq!(
        frames
            .iter()
            .filter(|frame| matches!(
                input_event(frame),
                Some(
                    Event::ProviderResponseFinishedReported(_)
                        | Event::ProviderAttemptFailedReported(_)
                )
            ))
            .count(),
        expected_attempts,
        "one outcome per finite attempt"
    );
    (outcomes, frames)
}

/// A parsed Codex failure clears partial output before the optional repetition
/// status. A rejected upgrade retains the backend seen by the prior attempt.
#[test]
fn codex_terminal_status_order_and_backend() {
    for reason in [
        ProviderStopReason::RepetitionDetected,
        ProviderStopReason::Error,
    ] {
        let last = if reason == ProviderStopReason::RepetitionDetected {
            serde_json::json!({"type":"response.output_text.delta","output_index":0,"delta":".".repeat(1024)})
        } else {
            serde_json::json!({"type":"response.failed","response":{"error":{"code":"invalid_prompt"}}})
        };
        let (_, frames) = run_codex_failures(
            tau_proto::PromptOperation::Inference,
            vec![vec![
                serde_json::json!({"type":"response.output_text.delta","output_index":0,"delta":"partial"}),
                last,
            ]],
            None,
        );
        let reports = frames
            .iter()
            .filter_map(input_event)
            .filter_map(|event| match event {
                Event::ProviderResponseUpdatedReported(update) => update
                    .status
                    .as_ref()
                    .filter(|s| s.clear_response)
                    .map(|s| s.text.as_str()),
                Event::ProviderResponseFinishedReported(finished) => {
                    assert_eq!(finished.stop_reason, reason);
                    assert!(finished.error.as_deref().expect("terminal error").len() <= 520);
                    assert!(finished.output_items.is_empty());
                    Some("finished")
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(reports[0].contains("discarding partial output"));
        if reason == ProviderStopReason::RepetitionDetected {
            assert!(reports[1].contains("repetition detected"));
            assert_eq!(&reports[2..], ["finished"]);
        } else {
            assert_eq!(&reports[1..], ["finished"]);
        }
    }

    let prior = ProviderBackend {
        kind: ProviderBackendKind::Responses,
        base_url: "https://prior.invalid".to_owned(),
        transport: ProviderBackendTransport::Websocket,
        stale_chain_fallback: false,
    };
    let (outcomes, _) = run_codex_failures(
        tau_proto::PromptOperation::Inference,
        vec![vec![]],
        Some(prior.clone()),
    );
    assert!(
        matches!(outcomes.as_slice(), [Event::ProviderResponseFinishedReported(report)] if report.backend.as_ref() == Some(&prior))
    );
}

/// Failed and incomplete envelopes retain final accounting through the actual
/// extension report without success, continuation, or intermediate usage sums.
#[test]
fn codex_failure_terminal_reports_final_accounting_once() {
    for kind in ["response.incomplete", "response.failed"] {
        let outcomes = run_failure_accounting(
            tau_proto::PromptOperation::Inference,
            vec![serde_json::json!({
                "type": kind,
                "response": {
                    "id": "resp_final_failure", "end_turn": false,
                    "error": {"code": "invalid_prompt"},
                    "incomplete_details": {"reason": "interrupted"},
                    "usage": {"input_tokens": 100, "output_tokens": 7,
                        "input_tokens_details": {"cached_tokens": 20, "cache_write_tokens": 9}}
                }
            })],
        );
        let [Event::ProviderResponseFinishedReported(terminal)] = outcomes.as_slice() else {
            panic!("one deterministic terminal");
        };
        assert_eq!(terminal.provider_attempt.get(), 1);
        assert_eq!(terminal.stop_reason, ProviderStopReason::Error);
        assert!(terminal.output_items.is_empty());
        assert_eq!(
            terminal.failure_kind,
            Some(tau_proto::ProviderFailureKind::RequestRejected)
        );
        assert_eq!(
            terminal.provider_response_id.as_deref(),
            Some("resp_final_failure")
        );
        let usage = terminal.usage.as_ref().expect("usage");
        assert_eq!(
            (
                usage.prompt_sent_tokens,
                usage.prompt_cached_tokens,
                usage.response_received_tokens
            ),
            (100, 20, 7)
        );
        assert_eq!(usage.cache.as_ref().expect("cache").write_tokens, Some(9));
    }
}

/// Each failed attempt reports its own accounting. A successor cannot inherit
/// the predecessor's usage or use its response ID as a continuation anchor.
#[test]
fn codex_retry_then_failure_does_not_accumulate_or_invent_usage() {
    for final_usage in [
        serde_json::Value::Null,
        serde_json::json!({"output_tokens": 0}),
    ] {
        let outcomes = run_failure_accounting(
            tau_proto::PromptOperation::Inference,
            vec![
                serde_json::json!({"type":"response.failed","response":{
                "id":"resp_retry","error":{"code":"server_error"},
                "usage":{"input_tokens":999,"output_tokens":999}}}),
                serde_json::json!({"type":"response.incomplete","response":{
                "incomplete_details":{"reason":"max_output_tokens"},"usage": final_usage}}),
            ],
        );
        let [
            Event::ProviderAttemptFailedReported(failed),
            Event::ProviderResponseFinishedReported(terminal),
        ] = outcomes.as_slice()
        else {
            panic!("retryable failure followed by terminal");
        };
        assert_eq!(failed.provider_response_id.as_deref(), Some("resp_retry"));
        let pool = failed
            .ws_pool_delta
            .as_ref()
            .expect("measured pool activity");
        assert_eq!(pool.upgrades, 1);
        assert_eq!(pool.silent_reconnects, 0);
        let usage = failed.usage.as_ref().expect("first-attempt usage");
        assert_eq!(
            (usage.prompt_sent_tokens, usage.response_received_tokens),
            (999, 999)
        );
        assert_eq!(terminal.provider_attempt.get(), 2);
        assert!(terminal.provider_response_id.is_none());
        assert_eq!(terminal.usage.is_some(), !final_usage.is_null());
        if let Some(usage) = &terminal.usage {
            assert_eq!(
                (usage.prompt_sent_tokens, usage.response_received_tokens),
                (0, 0)
            );
        }
    }
}

/// Standalone failures are finite reports, not provider-owned exhaustion. The
/// harness decides whether to admit another attempt and accounts each report.
#[test]
fn codex_compaction_finite_failures_preserve_each_attempt_accounting() {
    for final_has_usage in [false, true] {
        let events = (1..=5)
            .map(|attempt| {
                let mut response = serde_json::json!({
                    "id": format!("resp_retry_{attempt}"), "end_turn": false,
                    "error": {"code": "server_error"},
                    "usage": {"input_tokens": attempt * 10, "output_tokens": attempt}
                });
                if attempt == 5 && !final_has_usage {
                    response["usage"] = serde_json::Value::Null;
                    response["id"] = serde_json::Value::Null;
                }
                serde_json::json!({"type": "response.failed", "response": response})
            })
            .collect();
        let outcomes =
            run_failure_accounting(tau_proto::PromptOperation::StandaloneCompaction, events);
        assert_eq!(outcomes.len(), 5);
        for (index, outcome) in outcomes.iter().enumerate() {
            let Event::ProviderAttemptFailedReported(failed) = outcome else {
                panic!("provider must not impose a logical retry budget");
            };
            let has_usage = index < 4 || final_has_usage;
            assert_eq!(failed.usage.is_some(), has_usage);
            let response_id = format!("resp_retry_{}", index + 1);
            assert_eq!(
                failed.provider_response_id.as_deref(),
                has_usage.then_some(response_id.as_str())
            );
            if let Some(usage) = &failed.usage {
                assert_eq!(
                    (usage.prompt_sent_tokens, usage.response_received_tokens),
                    ((index as u64 + 1) * 10, index as u64 + 1)
                );
            }
        }
    }
}
