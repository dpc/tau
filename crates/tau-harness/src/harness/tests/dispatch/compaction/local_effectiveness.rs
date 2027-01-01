//! A successful local compaction publishes four stable ordinary-context
//! estimates.

use super::*;

#[test]
fn chat_completions_compaction_persists_same_snapshot_context_estimates() {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let mut h = quiet_provider_harness(&state).expect("start");
    enable_remote_compaction_for_test_model(&mut h);
    h.provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("test model")
        .supports_standalone_compaction = true;
    let cid = ensure_test_user_agent(&mut h);
    append_byte_fit_text(&mut h, &cid, "long prefix ".repeat(120));
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        test_session_id("s1"),
        Some(agent_id.as_str()),
    );
    let compact = read_nth_prompt_created(&h, 0);
    append_byte_fit_text(&mut h, &cid, "retained suffix ".repeat(60));
    let narrative = "s".repeat(40);
    let mut response = standalone_compaction_success_response(&compact, &narrative);
    response.output_items = vec![ContextItem::LocalCompactionNarrative(
        tau_proto::LocalCompactionNarrativeItem { narrative },
    )];
    response.backend = Some(tau_proto::ProviderBackend {
        kind: tau_proto::ProviderBackendKind::ChatCompletions,
        base_url: "http://localhost/v1".to_owned(),
        transport: Default::default(),
        stale_chain_fallback: false,
    });
    response.usage = Some(tau_proto::ProviderTokenUsage {
        prompt_sent_tokens: 9_999,
        response_received_tokens: 777,
        ..Default::default()
    });
    h.handle_provider_response_finished(response)
        .expect("accept local summary");

    let live = event_log_events(&h)
        .into_iter()
        .find(|event| matches!(event, Event::AgentCompacted(_)))
        .expect("accepted boundary");
    let Event::AgentCompacted(compacted) = &live else {
        unreachable!("the event was selected by type");
    };
    let estimate = compacted.effectiveness.as_ref().expect("local estimates");
    assert_eq!(estimate.estimator, "tau-chat-completions-visible-v2");
    let prefix = estimate.prefix_before.expect("prefix").get();
    let before = estimate.total_before.expect("total before").get();
    let after = estimate.total_after.expect("total after").get();
    // The timestamped ToolData recap uses ceil(107 UTF-8 bytes / 4) plus role
    // framing.
    assert_eq!(
        estimate.replacement_after,
        Some(tau_proto::TokenCount::new(31))
    );
    assert!((360..9_999).contains(&prefix));
    assert_eq!(before - prefix, after - 31);
    assert!(
        before - prefix > 240,
        "retained suffix and recipe contribute"
    );

    h.shutdown().expect("flush accepted boundary");
    let mut cold =
        quiet_provider_harness_with_start_reason(&state, tau_proto::SessionStartReason::Resume)
            .expect("resume");
    let records = cold
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("replayed agent journal");
    assert_eq!(
        records
            .iter()
            .find(|record| matches!(record.event, Event::AgentCompacted(_)))
            .map(|record| &record.event),
        Some(&live)
    );
    cold.shutdown().expect("shutdown");
}
