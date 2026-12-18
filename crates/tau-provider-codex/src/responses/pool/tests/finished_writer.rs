use std::time::Instant;

use super::*;

/// Seed an otherwise eligible socket after the idle ping has actually failed.
fn pool_with_finished_writer(config: &ResponsesConfig, key: PoolKey) -> WsPool {
    let conn = WsConn::with_failing_ping(config.api_key.clone());
    let deadline = Instant::now() + Duration::from_secs(2);
    while !conn.writer_is_finished() {
        assert!(Instant::now() < deadline, "writer did not finish");
        thread::yield_now();
    }
    assert!(!conn.reader_is_finished());
    let mut pool = WsPool::new();
    pool.release(key, conn);
    pool
}

#[test]
fn finished_writer_is_a_pool_miss_even_with_a_running_reader() {
    let config = make_config("https://chatgpt.com/backend-api", Some("acc"));
    let key = pool_key_for(&config, "test-agent", tau_proto::PromptOriginator::User);
    let mut pool = pool_with_finished_writer(&config, key.clone());
    assert!(pool.checkout(&key, &config.api_key).is_none());
    assert_eq!(pool.len(), 0);
}

/// Ordinary inference must keep its repair budget; local summaries have none.
#[test]
fn finished_writer_is_rejected_before_shared_dispatch() {
    for mode in [ResponseMode::Ordinary, ResponseMode::LocalSummary] {
        let (addr, server) = spawn_fake_codex_server();
        let config = make_config(&format!("http://{addr}/backend-api"), Some("acc"));
        let session = tau_proto::SessionId::parse("finished-writer").expect("session");
        let agent = tau_proto::AgentId::parse("test-agent").expect("agent");
        let request = PromptPayload {
            system_prompt: "sys",
            context: context(&[user_msg("next")]),
            hosted_tools: &[],
            tools: &[],
            params: tau_proto::ModelParams::default(),
            tool_choice: tau_proto::ToolChoice::default(),
            compaction: None,
            originator: &tau_proto::PromptOriginator::User,
            session_id: &session,
            agent_id: &agent,
            debug_provider_requests: false,
        };
        let key = PoolKey::for_request(&config, &request);
        let pool = pool_with_finished_writer(&config, key);
        let shared = SharedWsPool::new(Arc::new(crate::test_network_policy()));
        shared.inner.lock().expect("shared pool").pool = pool;
        let mut correlation = AttemptCaptureCorrelation::new(crate::LogicalAttempt::new(1));
        run_response_through_shared_pool(
            &shared,
            &config,
            "ap-fresh",
            &request,
            Some(&mut correlation),
            mode,
            &mut NeverAbort,
            &mut |_| {},
            &mut None,
        )
        .expect("first attempt on a fresh connection");
        assert_eq!(correlation.snapshot().wire_dispatches(), 1);
        assert_eq!(shared.stats().expect("pool stats").silent_reconnects, 0);
        let state = server.lock_state();
        assert_eq!(state.upgrade_count, 1);
        assert_eq!(state.requests.len(), 1);
        assert!(state.requests[0].get("previous_response_id").is_none());
    }
}
