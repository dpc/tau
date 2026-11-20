use super::*;

/// A report immediately behind terminal can arrive before binding. No later
/// dequeue or request is needed; a third tail cannot pass the one-slot lane.
#[test]
fn reported_timing_survives_terminal_return_without_draining_idle_lane() {
    let report = |ms: u64| {
        format!(
            r#"{{"t\u0079pe":"responsesapi.websocket_tim\u0069ng","timing_metrics":{{"response_id":"resp_private","timing_scope":"logical_turn","engine_queue_max_ms":{ms},"pre_inference_ms":-1,"num_engine_calls":0,"private_data":"never persist"}}}}"#
        )
    };
    let server = TestWsServer::spawn(ServerScript::Frames(vec![
        r#"{"type":"response.completed","response":{"id":"resp_private","usage":{"output_tokens":7}}}"#.into(),
        report(11), report(12), report(13),
    ]));
    let mut config = test_responses_config();
    config.base_url = server.base_url();
    let fixture = PromptFixture::new();
    let mut request = fixture.payload();
    request.debug_provider_requests = true;
    let mut conn = WsConn::connect(
        &config,
        "thread-local",
        &crate::test_network_policy(),
        &mut NeverAbort,
    )
    .expect("connect");
    let (tx, rx) = std_mpsc::channel();
    let exact = Arc::new(AtomicBool::new(false));
    let observed_exact = Arc::clone(&exact);
    conn.message_read_timing
        .reported
        .install_test_worker(move |c| {
            assert!(
                observed_exact.load(Ordering::Acquire),
                "exact response gets first admission"
            );
            tx.send(c).expect("receive capture");
        });
    let dispatch =
        path_crate_attempt_failure::AttemptCaptureCorrelation::new(crate::LogicalAttempt::new(7))
            .next_dispatch();
    let result = conn
        .run_response_with_capture_submit(
            &config,
            "ap-test",
            &request,
            Some(dispatch),
            None,
            ResponseMode::Ordinary,
            &mut NeverAbort,
            &mut |_| {},
            &mut |_| {},
            |capture| {
                if capture.class() == tau_proto::ProviderDebugCaptureClass::WebsocketResponse {
                    exact.store(true, Ordering::Release);
                }
            },
        )
        .expect("terminal, no tail dequeue");
    assert_eq!(result.state.output_tokens, Some(7));
    for ms in [11, 12] {
        let capture = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("already-read tail");
        assert_eq!(
            capture.class(),
            tau_proto::ProviderDebugCaptureClass::CodexReportedTiming
        );
        assert_eq!(
            capture.agent_prompt_id().expect("prompt").as_str(),
            "ap-test"
        );
        assert_eq!(capture.session_id(), request.session_id);
        let value: serde_json::Value = serde_json::from_slice(capture.json()).expect("record");
        assert_eq!(
            value,
            serde_json::json!({"schema":"tau.codex_reported_timing","schema_version":1,"logical_attempt":7,"wire_dispatch":1,"timing_scope":"logical_turn","provider_reported":{
            "pre_inference_ms":null,"engine_queue_max_ms":ms as f64,"first_sampled_message_ttft_ms":null,"client_tool_pause_total_ms":null,"total_turn_time_s":null,"num_engine_calls":0}})
        );
    }
    drop(conn);
    server.join();
    assert!(
        rx.recv_timeout(Duration::from_secs(5)).is_err(),
        "third report behind blocked send cannot be observed"
    );
}

/// Prior-owner, malformed, ambiguous, oversized and ineligible reports cannot
/// follow a prompt switch into a valid destination, even with a working sink.
#[test]
fn reported_timing_requires_bindings_and_fresh_capture_permission() {
    let tap = reported_timing::Tap::default();
    let (tx, rx) = std_mpsc::channel();
    tap.install_test_worker(move |capture| tx.send(capture).expect("capture"));
    let fixture = PromptFixture::new();
    let mut request = fixture.payload();
    request.debug_provider_requests = true;
    let dispatch =
        path_crate_attempt_failure::AttemptCaptureCorrelation::new(crate::LogicalAttempt::new(1))
            .next_dispatch();
    let mut owner = None;
    let select = |owner: &mut Option<Arc<reported_timing::Window>>,
                  request: &PromptPayload<'_>,
                  prompt,
                  mode| {
        tap.select(owner, request, prompt, mode, Some(&dispatch));
    };
    let report = r#"{"type":"responsesapi.websocket_timing","timing_metrics":{"timing_scope":"logical_turn","response_id":"first"}}"#;
    let bind = |window: &reported_timing::Window, id: &str| {
        let mut state = StreamState::new();
        state.provider_terminal_event = Some(serde_json::json!({"response":{"id":id}}));
        state.response_id = Some(id.to_owned());
        window.bind(&state);
    };
    // An admitted but unbound candidate may not pick up a later owner,
    // even when that owner accepts an identically spelled provider ID.
    select(&mut owner, &request, "first", ResponseMode::Ordinary);
    assert!(owner.is_some());
    tap.observe(report);
    select(&mut owner, &request, "second", ResponseMode::Ordinary);
    bind(owner.as_ref().expect("eligible"), "first");
    tap.observe(&report.replace("\"first\"", "\"unmatched\""));
    tap.observe(&report.replace("\"first\"", "\"unmatched\",\"response_id\":\"first\""));
    tap.observe(&report.replace("\"type\":", "\"type\":\"other\",\"type\":"));
    tap.observe(&report.replace("\"logical_turn\"", "\"unknown\""));
    tap.observe(&format!(r#"{{"nested":{report}}}"#));
    tap.observe(&format!("{report} garbage"));
    tap.observe(&format!("{report}{}", " ".repeat(64 * 1024)));
    tap.observe(r#"{"type":"responsesapi.websocket_timing","timing_metrics":["first","logical_turn",1,1,1,1,1,1]}"#);
    tap.observe(report);
    let only = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("one matching report");
    assert_eq!(only.agent_prompt_id().expect("prompt").as_str(), "second");
    for (eligible, mode) in [
        (false, ResponseMode::Ordinary),
        (true, ResponseMode::Compact),
        (true, ResponseMode::LocalSummary),
    ] {
        request.debug_provider_requests = eligible;
        select(&mut owner, &request, "third", mode);
        assert!(owner.is_none());
        tap.observe(report);
    }
    drop(tap);
    assert!(matches!(
        rx.recv_timeout(Duration::from_secs(5)),
        Err(std_mpsc::RecvTimeoutError::Disconnected)
    ));
}

/// A burst while the semantic owner is still streaming cannot fill the shared
/// debug FIFO ahead of that dispatch's evidence, or produce unbounded files.
#[test]
fn reported_timing_limits_submissions_from_one_dispatch() {
    let tap = reported_timing::Tap::default();
    let (tx, rx) = std_mpsc::channel();
    tap.install_test_worker(move |capture| tx.send(capture).expect("capture"));
    let fixture = PromptFixture::new();
    let mut request = fixture.payload();
    request.debug_provider_requests = true;
    let dispatch =
        path_crate_attempt_failure::AttemptCaptureCorrelation::new(crate::LogicalAttempt::new(1))
            .next_dispatch();
    let mut owner = None;
    tap.select(
        &mut owner,
        &request,
        "prompt",
        ResponseMode::Ordinary,
        Some(&dispatch),
    );
    let mut state = StreamState::new();
    state.response_id = Some("r".into());
    state.provider_terminal_event = Some(serde_json::json!({"response":{"id":"r"}}));
    for _ in 0..12 {
        tap.observe(r#"{"type":"responsesapi.websocket_timing","timing_metrics":{"timing_scope":"logical_turn","response_id":"r"}}"#);
    }
    assert!(rx.try_recv().is_err());
    owner.as_ref().expect("selected").bind(&state);
    for _ in 0..4 {
        rx.recv_timeout(Duration::from_secs(5))
            .expect("bounded burst");
    }
    drop(tap);
    assert!(matches!(
        rx.recv_timeout(Duration::from_secs(5)),
        Err(std_mpsc::RecvTimeoutError::Disconnected)
    ));
}
