use super::*;

/// One failed materialization closes its own accounting interval without
/// pretending to accept context or finish the surrounding turn.
#[test]
fn failed_attempt_is_accounted_without_context_or_private_payload() {
    let root = tempfile::tempdir().expect("root");
    let agents = root.path().join("agents");
    let agent_id: AgentId = "retry-agent".parse().expect("agent");
    let prompt_id: tau_proto::AgentPromptId = "retry-prompt".parse().expect("prompt");
    create_trace_agent(
        &agents,
        agent_id.as_str(),
        tau_proto::AgentCreator::User,
        None,
        1,
    );
    append_trace_prompt_lifecycle(&agents, agent_id.as_str(), prompt_id.as_str(), 10);
    let mut store = tau_core::AgentStore::open_fixture(&agents).expect("store");
    store
        .append_agent_event_at(
            agent_id.as_str(),
            None,
            tau_core::AgentEventParent::Root,
            Event::ProviderAttemptFailed(tau_proto::ProviderAttemptFailed {
                dispatch_to_first_semantic_us: Some(1234),
                agent_id: agent_id.clone(),
                agent_prompt_id: prompt_id.clone(),
                retry: tau_proto::ProviderRetryPlan {
                    incomplete_thinking: false,
                    episode_id: prompt_id.clone(),
                    successor_agent_prompt_id: "retry-successor".parse().expect("successor"),
                    failed_attempts: 1,
                    previous_delay_millis: 0,
                    current_delay_millis: 1_000,
                    category: tau_proto::ProviderRetryCategory::Transport,
                    delay_millis: 1_000,
                    not_before_unix_millis: 1_000,
                },
                error: Some("private-failure-sentinel".into()),
                usage: Some(tau_proto::ProviderTokenUsage {
                    prompt_sent_tokens: 100,
                    prompt_cached_tokens: 25,
                    response_received_tokens: 7,
                    ..Default::default()
                }),
                estimated_api_cost_rates: Some(tau_proto::ESTIMATED_API_COST_FALLBACK),
                estimated_api_cost_increment: Some(tau_proto::EstimatedApiCost::from_picodollars(
                    123,
                )),
                backend: Some(private_backend()),
                provider_response_id: Some("private-provider-id-sentinel".into()),
                ws_pool_delta: Some(tau_proto::WsPoolDelta {
                    upgrades: 1,
                    silent_reconnects: 0,
                }),
            }),
            tau_proto::UnixMicros::new(30),
        )
        .expect("failed boundary");
    drop(store);
    let sessions_dir = root.path().join("sessions");
    let mut sessions = tau_core::SessionStore::open_fixture(&sessions_dir).expect("sessions");
    sessions
        .append_session_event(
            "trace-session",
            None,
            Event::SessionAgentLoaded(tau_proto::SessionAgentLoaded {
                main: true,
                agent_initialization_id: "retry-init".parse().expect("init"),
                session_id: "trace-session".parse().expect("session"),
                agent_id: agent_id.clone(),
                ephemeral: false,
            }),
        )
        .expect("membership");
    drop(sessions);
    let stats =
        crate::read_session_stats(&sessions_dir, &"trace-session".parse().expect("session"))
            .expect("stats")
            .expect("session");
    assert_eq!(stats.totals.inner_turns, 1);
    assert_eq!(stats.totals.cached_input_tokens, 25);
    assert_eq!(stats.totals.uncached_input_tokens, 75);
    assert_eq!(stats.totals.output_tokens, 7);
    assert_eq!(stats.totals.estimated_api_cost.as_picodollars(), 123);
    assert_eq!(stats.totals.tool_calls, 0);
    assert_eq!(stats.totals.outer_turns_finished, 0);

    let performance = export_trace(
        &agents,
        &agent_id,
        DescendantSelection::RootOnly,
        AgentTraceFormat::AgentPerformanceJsonl,
    )
    .expect("performance");
    let rows = rows_or_empty(&performance);
    let row = rows
        .iter()
        .find(|row| row["record_type"] == "provider_prompt")
        .expect("attempt");
    let planned = &row["retry_successor_agent_prompt_id"];
    assert_eq!(row["dispatch_to_first_semantic_us"], 1234);
    assert_eq!(planned, "retry-successor");
    assert!(row.get("final_status_disposition").is_none());
    assert_eq!(
        rows.iter()
            .filter(|row| row["record_type"] == "provider_prompt")
            .count(),
        1
    );
    assert_eq!(row["terminal_present"], true);
    assert_eq!(row["recorded_at_wall_elapsed_us"], 20);
    assert_eq!(row["prompt_sent_tokens"], 100);
    assert_eq!(row["response_received_tokens"], 7);
    assert_eq!(row["estimated_api_cost_picodollars"], 123);

    let context = export_trace(
        &agents,
        &agent_id,
        DescendantSelection::RootOnly,
        AgentTraceFormat::AgentContextJsonl,
    )
    .expect("context");
    let rows = rows_or_empty(&context);
    assert_eq!(
        rows.iter()
            .filter(|row| row["record_type"] == "inference_failed")
            .count(),
        1
    );
    assert!(
        !rows
            .iter()
            .any(|row| row["record_type"] == "inference_finished")
    );

    let options = crate::CacheOptions {
        state_dir: root.path().into(),
        scope: crate::CacheScope::Agent {
            agent_id: agent_id.clone(),
            include_descendants: false,
        },
        prompt: None,
        selection: Default::default(),
        view: crate::CacheView::Summary,
        limits: Default::default(),
        producer_build: "fixture".into(),
        index: None,
    };
    let report = crate::read_cache_report(&options).expect("cache report");
    let mut bytes = Vec::new();
    report.write_jsonl(&mut bytes).expect("cache JSONL");
    let cache = String::from_utf8(bytes).expect("UTF-8");
    let rows = rows_or_empty(&cache);
    let row = rows
        .iter()
        .find(|row| row["record_kind"] == "canonical_response")
        .expect("cache attempt");
    assert_eq!(row["canonical"]["attempt_failed"], true);
    assert_eq!(row["canonical"]["provider_attempt"], 1);
    assert_eq!(row["canonical"]["input_tokens"], 100);
    assert_eq!(row["canonical"]["ws_pool_delta"]["upgrades"], 1);
    for output in [&performance, &context, &cache] {
        for private in [
            "private-failure-sentinel",
            "private-provider-id-sentinel",
            "private-backend-sentinel",
        ] {
            assert!(
                !output.contains(private),
                "private payload leaked: {private}"
            );
        }
    }
    let otlp = export_trace(
        &agents,
        &agent_id,
        DescendantSelection::RootOnly,
        AgentTraceFormat::OtlpJson,
    )
    .expect("OTLP");
    let otlp: serde_json::Value = serde_json::from_str(&otlp).expect("OTLP JSON");
    let spans = otlp["resourceSpans"][0]["scopeSpans"][0]["spans"]
        .as_array()
        .expect("spans");
    let llm = spans
        .iter()
        .filter(|span| {
            span["attributes"].as_array().is_some_and(|attrs| {
                attrs.iter().any(|attr| {
                    attr["key"] == "openinference.span.kind"
                        && attr["value"]["stringValue"] == "LLM"
                })
            })
        })
        .collect::<Vec<_>>();
    assert_eq!(llm.len(), 1);
    assert_eq!(llm[0]["endTimeUnixNano"], "30000");
    assert!(
        llm[0]["attributes"]
            .as_array()
            .expect("attrs")
            .iter()
            .any(|attr| attr["key"] == "llm.token_count.prompt"
                && attr["value"]["intValue"] == "100")
    );

    append_trace_prompt_lifecycle(&agents, agent_id.as_str(), "retry-successor", 40);
    let retry = export_trace(
        &agents,
        &agent_id,
        DescendantSelection::RootOnly,
        AgentTraceFormat::AgentPerformanceJsonl,
    )
    .expect("retry");
    let retry_rows = rows_or_empty(&retry);
    let successor = retry_rows
        .iter()
        .find(|candidate| &candidate["agent_prompt_id"] == planned)
        .expect("materialized retry");
    assert!(successor.get("dispatch_to_first_semantic_us").is_none());
    assert_eq!(successor["terminal_present"], false);
    assert!(successor.get("prompt_sent_tokens").is_none());
    assert!(successor.get("retry_successor_agent_prompt_id").is_none());
}
