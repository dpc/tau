mod frontier;

use std::cell::Cell;
use std::collections::VecDeque;
#[cfg(unix)]
use std::os::unix::fs as unix_fs;
use std::sync as path_std_sync;
use std::time::Duration;

use super::*;

/// Builds a response with repeated declarations for exact first-occurrence
/// tests.
fn history_response(agent_id: &AgentId, prompt: &str) -> Event {
    let call = tau_proto::ToolCallItem {
        call_id: tau_proto::ToolCallId::new("repeated-call"),
        name: tau_proto::ToolName::new("test_tool"),
        tool_type: tau_proto::ToolType::Function,
        arguments: tau_proto::CborValue::Null,
        raw_arguments_json: None,
        responses_envelope: None,
    };
    let mut other = call.clone();
    other.call_id = tau_proto::ToolCallId::new("other-call");
    Event::ProviderResponseFinished(tau_proto::ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        agent_prompt_id: prompt.parse().expect("prompt id"),
        agent_id: agent_id.clone(),
        output_items: vec![
            tau_proto::ContextItem::ToolCall(other),
            tau_proto::ContextItem::ToolCall(call.clone()),
            tau_proto::ContextItem::ToolCall(call),
        ],
        stop_reason: tau_proto::ProviderStopReason::ToolCalls,
        error: None,
        failure_kind: None,
        context_limit_telemetry: None,
        interrupted_retry: false,
        accepted_trailer_text: Vec::new(),
        full_tool_call_displays: Vec::new(),
        streamed_tool_items: Vec::new(),
        final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
        recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        provider_attempt: Default::default(),
        automatic_compaction_decision: None,
        originator: Default::default(),
        usage: None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_response_id: None,
        ws_pool_delta: None,
    })
}

/// Gives projection-only test facts stable sequence and declaration identities.
fn history_record(seq: u64, event: Event) -> PersistedAgentEvent {
    PersistedAgentEvent {
        trace_origin: None,
        observation_id: tau_proto::ObservationId::from_bytes([seq as u8; 16]),
        seq: PersistedAgentEventSeq::new(seq),
        source: None,
        fold_semantics: AgentJournalFoldSemantics::for_new_event(&event),
        event,
        parent: AgentEventParent::InheritHead,
        recorded_at: UnixMicros::new(seq + 1),
    }
}

/// Tool calls count before the turn ends; synthetic failures do not.
/// Repeated identical notices must track the latest occurrence after eviction.
#[test]
fn unanswered_internal_prompt_tracks_success_in_managed_and_ephemeral_history() {
    let temp = tempfile::tempdir().expect("root");
    let id = AgentId::parse("notice").expect("agent");
    let notice = Event::AgentUserMessageInjected(tau_proto::AgentUserMessageInjected {
        discovery_context: None,
        agent_id: id.clone(),
        text: "notice".to_owned(),
        message_class: tau_proto::PromptMessageClass::Internal,
        inference_activation: false,
    });
    let Event::ProviderResponseFinished(mut failure) = history_response(&id, "failed") else {
        unreachable!()
    };
    failure.output_items.clear();
    failure.interrupted_retry = true;
    failure.stop_reason = tau_proto::ProviderStopReason::Error;

    let mut records = vec![history_record(0, notice.clone())];
    for (event, unanswered) in [
        (Event::ProviderResponseFinished(failure), true),
        (history_response(&id, "tools"), false),
        (notice, true),
    ] {
        records.push(history_record(records.len() as u64, event));
        let mut store = AgentStore::read_only(temp.path());
        store.ephemeral_events.insert(id.clone(), records.clone());
        let check = |store: &AgentStore| {
            assert_eq!(
                store.loaded_internal_prompt_matches(&id, |s| s == "notice"),
                Some(true)
            );
            assert_eq!(
                store.loaded_unanswered_internal_prompt_matches(&id, |s| s == "notice"),
                Some(unanswered)
            );
        };
        check(&store);
        let mut history = AgentHistory::from_records(records.clone());
        history.evict_before(history.accepted_count);
        store.managed_projections.insert(
            id.clone(),
            ManagedAgentProjection {
                origin: AgentJournalOrigin::ExistingPrepared,
                tree: AgentTree::from_events(id.clone(), &[]),
                summary: AgentSummary::default(),
                history,
            },
        );
        check(&store);
    }
}

/// Every internal input variant contributes exact branch-independent facts;
/// ordinary user inputs do not. Repeated text shares one retained payload,
/// while distinct payload storage necessarily grows with accepted history.
#[test]
fn managed_history_internal_text_facts_are_exact_and_quantified() {
    let agent_id = AgentId::parse("internal-facts").expect("agent");
    let text = "x".repeat(64 * 1024);
    let injected = |text: String, message_class| {
        Event::AgentUserMessageInjected(tau_proto::AgentUserMessageInjected {
            discovery_context: None,
            agent_id: agent_id.clone(),
            text,
            message_class,
            inference_activation: false,
        })
    };
    let submitted = Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
        internal_content: None,
        delayed: false,
        agent_id: agent_id.clone(),
        text: "submitted".to_owned(),
        trusted_internal_spans: Vec::new(),
        message_class: tau_proto::PromptMessageClass::Internal,
        internal_kind: None,
        originator: tau_proto::PromptOriginator::User,
        submission_source: tau_proto::PromptSubmissionSource::HarnessInternal,
        display_name: None,
        ctx_id: None,
        inference_activation: false,
    });
    let steered = Event::AgentPromptSteered(tau_proto::AgentPromptSteered {
        internal_content: None,
        delayed: false,
        agent_id: agent_id.clone(),
        text: "steered".to_owned(),
        trusted_internal_spans: Vec::new(),
        message_class: tau_proto::PromptMessageClass::Internal,
        internal_kind: None,
        submission_source: tau_proto::PromptSubmissionSource::HarnessInternal,
        ctx_id: None,
        inference_activation: false,
        self_compaction_terminal: None,
    });
    let mut records = vec![
        history_record(0, submitted.clone()),
        history_record(1, steered.clone()),
    ];
    for seq in 2..130 {
        records.push(history_record(
            seq,
            injected(text.clone(), tau_proto::PromptMessageClass::Internal),
        ));
    }
    records.push(history_record(
        130,
        injected("user only".to_owned(), tau_proto::PromptMessageClass::User),
    ));
    let mut history = AgentHistory::from_records(records.clone());
    assert_eq!(history.internal_prompt_texts.len(), 3);
    assert_eq!(
        history
            .internal_prompt_texts
            .keys()
            .map(String::len)
            .sum::<usize>(),
        65_552
    );
    assert!(!history.internal_prompt_texts.contains_key("user only"));
    assert!(!history.internal_prompt_texts.contains_key("Submitted"));
    history.evict_before(history.accepted_count);
    assert!(history.records.is_empty());
    assert!(history.internal_prompt_texts.contains_key("submitted"));
    assert!(history.internal_prompt_texts.contains_key("steered"));
    let mut appended = AgentHistory::default();
    for record in records {
        appended.push(record, 0);
    }
    assert_eq!(
        history.internal_prompt_texts,
        appended.internal_prompt_texts
    );
    for seq in 131..259 {
        let distinct = format!("{seq:04}{}", "y".repeat(64 * 1024 - 4));
        history.push(
            history_record(
                seq,
                injected(distinct, tau_proto::PromptMessageClass::Internal),
            ),
            0,
        );
    }
    history.evict_before(history.accepted_count);
    assert_eq!(history.internal_prompt_texts.len(), 131);
    // Text payload bytes only: excludes String/hash-table allocation overhead.
    assert_eq!(
        history
            .internal_prompt_texts
            .keys()
            .map(String::len)
            .sum::<usize>(),
        8_454_160
    );

    // Exercise the real acceptance boundary, unselected branches, eviction and
    // cold reconstruction rather than only the fact fold above.
    let temp = tempfile::tempdir().expect("root");
    let mut store = AgentStore::open_fixture(temp.path()).expect("store");
    store
        .append_agent_event(agent_id.as_str(), None, started_event(&agent_id))
        .expect("creation");
    let internal = injected(
        "injected".to_owned(),
        tau_proto::PromptMessageClass::Internal,
    );
    for event in [submitted, steered, internal] {
        let text = AgentHistory::internal_prompt_text(&event)
            .expect("internal")
            .to_owned();
        store
            .append_agent_event_at(
                agent_id.as_str(),
                None,
                AgentEventParent::Under(NodeId::new(999)),
                event.clone(),
                UnixMicros::new(10),
            )
            .expect_err("invalid append does not publish facts");
        assert_eq!(
            store.loaded_internal_prompt_matches(&agent_id, |found| found == text),
            Some(false)
        );
        store
            .append_agent_event_at(
                agent_id.as_str(),
                None,
                AgentEventParent::Root,
                event.clone(),
                UnixMicros::new(11),
            )
            .expect("separate branch");
        let mut user = event;
        match &mut user {
            Event::AgentPromptSubmitted(prompt) => {
                prompt.message_class = tau_proto::PromptMessageClass::User;
                prompt.text = "user submitted".to_owned();
            }
            Event::AgentPromptSteered(prompt) => {
                prompt.message_class = tau_proto::PromptMessageClass::User;
                prompt.text = "user steered".to_owned();
            }
            Event::AgentUserMessageInjected(prompt) => {
                prompt.message_class = tau_proto::PromptMessageClass::User;
                prompt.text = "user injected".to_owned();
            }
            _ => unreachable!("input fixture"),
        }
        store
            .append_agent_event_at(
                agent_id.as_str(),
                None,
                AgentEventParent::Root,
                user,
                UnixMicros::new(12),
            )
            .expect("user input");
    }
    for reopened in [false, true] {
        if reopened {
            drop(store);
            store = AgentStore::open_fixture(temp.path()).expect("cold store");
            store
                .prepare_existing_agent(agent_id.as_str())
                .expect("replay");
        }
        for cold in [false, true] {
            if cold {
                store
                    .managed_projections
                    .get_mut(&agent_id)
                    .expect("projection")
                    .history
                    .evict_before(7);
            }
            for text in ["submitted", "steered", "injected"] {
                assert_eq!(
                    store.loaded_internal_prompt_matches(&agent_id, |found| found == text),
                    Some(true)
                );
            }
            assert_eq!(
                store.loaded_internal_prompt_matches(&agent_id, |found| found.starts_with("user")),
                Some(false)
            );
        }
    }
}

/// A finite worker snapshot must merge with the current accepted suffix, not
/// the earlier request cut, without changing live facts or folded authority.
#[test]
fn managed_history_cache_prefetch_merges_current_pinned_suffix() {
    let temp = tempfile::tempdir().expect("temporary root");
    let agent_id = AgentId::parse("history-cache").expect("agent id");
    let owner = Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("owner"));
    let mut store = AgentStore::open_managed(temp.path(), owner.clone()).expect("store");
    store.reserve_new_agent(agent_id.as_str()).expect("reserve");
    store
        .append_agent_event(agent_id.as_str(), None, started_event(&agent_id))
        .expect("creation");
    assert_eq!(
        owner.wait_for_latest_durability_for_test(Duration::from_secs(2)),
        crate::DurabilityBarrierOutcome::Durable
    );
    let prefix = store
        .agent_history_prefix(&agent_id)
        .expect("capture")
        .expect("readable");
    assert_eq!(prefix.next_seq().get(), 1);
    let first = store.agent_events(agent_id.as_str()).expect("resident");
    store
        .evict_agent_history(&agent_id, Some(1))
        .expect("evict written prefix");
    assert!(store.agent_history_is_evicted(&agent_id));
    assert!(matches!(
        store.agent_events(agent_id.as_str()),
        Err(AgentStoreError::HistoryNotResident { .. })
    ));
    assert_eq!(
        store.agent_history_pin_usage(&agent_id, 1).expect("pin"),
        (0, 0)
    );
    let prefetched = std::thread::spawn(move || prefix.prefetch())
        .join()
        .expect("reader")
        .expect("valid prefix");
    // Accept records after the reader has already produced its result. The
    // result must never replace or omit these current accepted facts.
    store
        .append_agent_event(
            agent_id.as_str(),
            None,
            display_name_event(&agent_id, "after read"),
        )
        .expect("append while cold");
    store
        .append_agent_message_fact_at(
            agent_id.as_str(),
            None,
            Event::MessageDelivered(tau_proto::MessageDelivered::new(
                tau_proto::MessagePublisherId::parse("cache-test").expect("publisher"),
                MessageAgentTarget::new(agent_id.as_str()),
                tau_proto::MessageFactId::new("late-message"),
                tau_proto::MessageParty {
                    stable_id: "sender".into(),
                    display_name: None,
                    sender_auth: None,
                    sender_trust: None,
                },
                None,
                "accepted after reader completion",
            )),
            UnixMicros::new(12),
        )
        .expect("raw append while cold");
    let projection = &store.managed_projections[&agent_id];
    let suffix = projection.history.records.clone();
    let accepted_bytes = projection.history.encoded_event_bytes;
    let nodes = projection.tree.nodes().len();
    assert_eq!(
        store.agent_history_pin_usage(&agent_id, 1).expect("pin"),
        (
            managed_agent_encoded_event_bytes(&suffix.iter().cloned().collect::<Vec<_>>()),
            2
        ),
    );
    assert_eq!(
        owner.wait_for_latest_durability_for_test(Duration::from_secs(2)),
        crate::DurabilityBarrierOutcome::Durable
    );
    // The write frontier overtook the captured cut; the request pin still
    // prevents ordinary eviction from dropping the merge suffix.
    store
        .evict_agent_history(&agent_id, Some(1))
        .expect("preserve request cut");
    assert_eq!(store.managed_projections[&agent_id].history.records, suffix);
    store
        .install_agent_history_prefix(prefetched)
        .expect("atomic cache handoff");
    let expected: Vec<_> = first.into_iter().chain(suffix.iter().cloned()).collect();
    assert_eq!(
        store.agent_events(agent_id.as_str()).expect("complete"),
        expected
    );
    assert!(!store.agent_history_is_evicted(&agent_id));
    assert_eq!(store.loaded_agent_record_count(&agent_id), Some(3));
    let projection = &store.managed_projections[&agent_id];
    assert_eq!(projection.history.encoded_event_bytes, accepted_bytes);
    assert_eq!(projection.tree.nodes().len(), nodes);
    assert_eq!(projection.tree.display_name(), Some("after read"));
    store
        .evict_agent_history(&agent_id, None)
        .expect("release pin");
    let history = &store.managed_projections[&agent_id].history;
    assert_eq!(history.first_resident_seq, 3);
    assert!(history.records.is_empty());
    assert!(history.record_bytes.is_empty());
    assert_eq!(history.encoded_event_bytes, accepted_bytes);
    assert_eq!(store.loaded_agent_record_count(&agent_id), Some(3));
}

/// Test assertions must observe exact accepted records without warming a cold
/// cache, dropping its unwritten suffix, or changing protected-cut accounting.
#[test]
fn managed_history_test_snapshot_preserves_residency_and_unwritten_suffix() {
    let temp = tempfile::tempdir().expect("root");
    let agent = AgentId::parse("snapshot-oracle").expect("agent");
    let owner = Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("owner"));
    let mut store = AgentStore::open_managed(temp.path(), owner.clone()).expect("store");
    store.reserve_new_agent(agent.as_str()).expect("reserve");
    let creation = started_event(&agent);
    store
        .append_agent_event(agent.as_str(), None, creation.clone())
        .expect("creation");
    assert_eq!(
        owner.wait_for_latest_durability_for_test(Duration::from_secs(2)),
        crate::DurabilityBarrierOutcome::Durable
    );
    let resident = store.agent_events(agent.as_str()).expect("resident");
    assert_eq!(
        store
            .snapshot_agent_events_for_test(agent.as_str())
            .expect("snapshot"),
        resident
    );
    assert!(!store.agent_history_is_evicted(&agent));

    owner.arm_derived_work_pause_for_test();
    let written = display_name_event(&agent, "written");
    store
        .append_agent_event(agent.as_str(), None, written.clone())
        .expect("write");
    assert!(owner.wait_for_derived_work_pause_for_test(Duration::from_secs(2)));
    let cut = store
        .agent_history_prefix(&agent)
        .expect("capture")
        .expect("prefix")
        .next_seq()
        .get();
    store.evict_agent_history(&agent, None).expect("evict");
    let unwritten = display_name_event(&agent, "accepted but unwritten");
    store
        .append_agent_event(agent.as_str(), None, unwritten.clone())
        .expect("accept");
    let before = store.agent_history_pin_usage(&agent, cut).expect("pin");
    let snapshot = store.snapshot_agent_events_for_test(agent.as_str());
    let after = store
        .agent_history_pin_usage(&agent, cut)
        .expect("unchanged pin");
    let still_cold = store.agent_history_is_evicted(&agent);
    let written_cut = store
        .agent_history_prefix(&agent)
        .expect("capture")
        .expect("prefix")
        .next_seq()
        .get();
    owner.release_derived_work_pause_for_test();

    let snapshot = snapshot.expect("full accepted snapshot");
    assert_eq!(
        snapshot
            .iter()
            .map(|record| record.event.clone())
            .collect::<Vec<_>>(),
        vec![creation, written, unwritten]
    );
    assert_eq!(
        snapshot
            .iter()
            .map(|record| record.seq.get())
            .collect::<Vec<_>>(),
        vec![0, 1, 2]
    );
    assert!(
        written_cut < snapshot.len() as u64,
        "oracle includes facts the paused worker has not written"
    );
    assert_eq!(before, after);
    assert!(still_cold);
    assert!(matches!(
        store.agent_events(agent.as_str()),
        Err(AgentStoreError::HistoryNotResident { .. })
    ));
}

/// A stale completion and a missing protected suffix must fail before changing
/// cache residency; neither can silently install an incomplete history.
#[test]
fn managed_history_cache_rejects_stale_completion_and_missing_suffix() {
    let temp = tempfile::tempdir().expect("temporary root");
    let agent_id = AgentId::parse("history-cache-authority").expect("agent id");
    let owner = Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("owner"));
    let mut store = AgentStore::open_managed(temp.path(), owner.clone()).expect("store");
    store.reserve_new_agent(agent_id.as_str()).expect("reserve");
    store
        .append_agent_event(agent_id.as_str(), None, started_event(&agent_id))
        .expect("creation");
    assert_eq!(
        owner.wait_for_latest_durability_for_test(Duration::from_secs(2)),
        crate::DurabilityBarrierOutcome::Durable
    );
    let prefix = store
        .agent_history_prefix(&agent_id)
        .expect("capture")
        .expect("readable");
    let old = prefix.prefetch().expect("read on test thread");
    store
        .append_agent_event(
            agent_id.as_str(),
            None,
            display_name_event(&agent_id, "later"),
        )
        .expect("append");
    assert_eq!(
        owner.wait_for_latest_durability_for_test(Duration::from_secs(2)),
        crate::DurabilityBarrierOutcome::Durable
    );
    // Deliberately violate the caller's pin contract to exercise the handoff
    // invariant check rather than producing a successful partial history.
    store.evict_agent_history(&agent_id, None).expect("evict");
    assert!(matches!(
        store.install_agent_history_prefix(old),
        Err(AgentStoreError::InvalidEvent { .. })
    ));
    assert!(store.agent_history_is_evicted(&agent_id));
    assert_eq!(store.loaded_agent_record_count(&agent_id), Some(2));
    assert_eq!(
        store.agent(agent_id.as_str()).expect("tree").display_name(),
        Some("later")
    );
    let stale = store
        .agent_history_prefix(&agent_id)
        .expect("capture")
        .expect("readable")
        .prefetch()
        .expect("read on test thread");
    store
        .release_managed_agents(Duration::from_secs(2))
        .expect("release");
    store
        .prepare_existing_agent(agent_id.as_str())
        .expect("new lease");
    let recovered = store.agent_events(agent_id.as_str()).expect("recovered");
    store
        .evict_agent_history(&agent_id, None)
        .expect("cold replacement");
    assert!(matches!(
        store.install_agent_history_prefix(stale),
        Err(AgentStoreError::Persistence(
            PersistenceAdmissionError::StaleLease
        ))
    ));
    assert!(store.agent_history_is_evicted(&agent_id));
    assert_eq!(
        store
            .snapshot_agent_events_for_test(agent_id.as_str())
            .expect("unchanged"),
        recovered
    );
}

/// An off-loop completion must install only in its own store and generation,
/// and must retain the original creation and replay facts.
#[test]
fn existing_agent_recovery_handoff_keeps_exact_ownership_and_history() {
    let temp = tempfile::tempdir().expect("temporary root");
    let agent_id = AgentId::parse("off-loop-recovery").expect("agent id");
    let owner = Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("owner"));
    let mut store = AgentStore::open_managed(temp.path(), owner.clone()).expect("store");
    store.reserve_new_agent(agent_id.as_str()).expect("reserve");
    store
        .append_agent_event(agent_id.as_str(), None, started_event(&agent_id))
        .expect("creation");
    store
        .append_agent_event(
            agent_id.as_str(),
            None,
            display_name_event(&agent_id, "recovered"),
        )
        .expect("name");
    let original = store.agent_events(agent_id.as_str()).expect("live history");
    let request = store
        .existing_agent_preparation(&agent_id)
        .expect("capture while the old lease is still active");
    let timeout = Duration::from_secs(2);
    store
        .release_managed_agents(timeout)
        .expect("release old lease");

    let recovered = std::thread::spawn(move || request.recover())
        .join()
        .expect("worker joined")
        .expect("recovered old journal");
    assert_eq!(
        recovered.creation_observation_id(),
        Some(original[0].observation_id)
    );
    assert!(!store.has_managed_persistence_lease(&agent_id));
    let cleanup = recovered.lease().clone();
    let other_owner = Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("owner"));
    let mut other = AgentStore::open_managed(temp.path(), other_owner).expect("other store");
    assert!(matches!(
        other.install_recovered_agent(recovered),
        Err(AgentStoreError::Persistence(
            PersistenceAdmissionError::StaleLease
        ))
    ));
    assert!(!other.has_managed_persistence_lease(&agent_id));
    owner
        .release(&[cleanup], timeout)
        .expect("release rejected handoff");

    let recovered = store
        .existing_agent_preparation(&agent_id)
        .expect("capture again")
        .recover()
        .expect("prepare new generation");
    store.install_recovered_agent(recovered).expect("install");
    assert_eq!(
        store.agent_events(agent_id.as_str()).expect("history"),
        original
    );
    assert_eq!(
        store.loaded_agent_creation_record(&agent_id),
        original.first()
    );
    assert_eq!(
        store.agent(agent_id.as_str()).expect("tree").display_name(),
        Some("recovered")
    );
}

/// An empty prepared journal reserves its ID but needs an explicit creation
/// fact, even when recovery had to discard a partial first frame.
#[test]
fn recovered_empty_agent_accepts_one_matching_creation() {
    let id = AgentId::parse("empty-agent").expect("id");
    let other = AgentId::parse("other-agent").expect("other");
    for bytes in [&[][..], &[1, 2, 3]] {
        let temp = tempfile::tempdir().expect("root");
        let dir = temp.path().join(id.as_str());
        fs::create_dir(&dir).expect("agent dir");
        fs::write(dir.join("lock"), []).expect("lock");
        let journal = dir.join("events.cbor");
        fs::write(&journal, bytes).expect("journal");
        let owner = Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("owner"));
        let mut store = AgentStore::open_managed(temp.path(), owner).expect("store");
        assert!(
            store
                .existing_agent_preparation(&id)
                .expect("request")
                .expect_creation(tau_proto::ObservationId::from_bytes([1; 16]))
                .recover()
                .is_err()
        );
        assert_eq!(fs::read(&journal).expect("unchanged"), bytes);
        store.prepare_existing_agent(id.as_str()).expect("prepare");
        assert!(store.agent_id_is_reserved(id.as_str()));
        assert!(
            store
                .append_agent_event(id.as_str(), None, started_event(&other))
                .is_err()
        );
        assert!(!store.agent_is_known_for_routing(id.as_str()));
        let start = started_event(&id);
        store
            .append_agent_event(id.as_str(), None, start.clone())
            .expect("creation");
        assert!(store.agent_is_known_for_routing(id.as_str()));
        assert!(
            store
                .append_agent_event(id.as_str(), None, start.clone())
                .is_err()
        );
        store
            .release_managed_agents(Duration::from_secs(2))
            .expect("release");
        let cold = AgentStore::read_only(temp.path())
            .agent_events(id.as_str())
            .expect("cold replay");
        assert_eq!(cold.len(), 1);
        assert_eq!(cold[0].event, start);
    }
}

/// A historical reopen must neither take a foreign writer's lock nor keep a
/// replacement generation, even when its journal has a repairable tail.
#[test]
fn historical_agent_reopen_rejects_foreign_writer_and_replaced_creation() {
    let temp = tempfile::tempdir().expect("temporary root");
    let agent_id = AgentId::parse("historical-reopen").expect("agent id");
    let first = tau_proto::ObservationId::from_bytes([1; 16]);
    let replacement = tau_proto::ObservationId::from_bytes([2; 16]);
    let timeout = Duration::from_secs(2);
    let owner = Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("owner"));
    let mut store = AgentStore::open_managed(temp.path(), owner).expect("store");
    let foreign_owner =
        Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("foreign owner"));
    let mut foreign = AgentStore::open_managed(temp.path(), foreign_owner.clone()).expect("store");
    let start = |store: &mut AgentStore, observation_id| {
        store.reserve_new_agent(agent_id.as_str()).expect("reserve");
        store
            .append_agent_event_at_with_observation_id(
                agent_id.as_str(),
                None,
                AgentEventParent::InheritHead,
                started_event(&agent_id),
                UnixMicros::new(1),
                observation_id,
            )
            .expect("creation");
    };
    let prepare = |store: &AgentStore, expected| {
        store
            .existing_agent_preparation(&agent_id)
            .expect("capture")
            .expect_creation(expected)
    };
    start(&mut store, first);
    let historical = prepare(&store, first);
    store
        .release_managed_agents(timeout)
        .expect("release old writer");
    let directory = temp.path().join(agent_id.as_str());
    fs::rename(&directory, temp.path().join("retired-generation")).expect("move old generation");

    start(&mut foreign, replacement);
    assert_eq!(
        foreign_owner.wait_for_latest_durability_for_test(timeout),
        crate::DurabilityBarrierOutcome::Durable
    );
    let journal = directory.join("events.cbor");
    let intact = fs::read(&journal).expect("foreign journal");
    assert!(matches!(
        prepare(&store, replacement).recover(),
        Err(AgentStoreError::Persistence(
            PersistenceAdmissionError::StreamLocked
        ))
    ));
    assert!(agent_is_locked(temp.path(), agent_id.as_str()).expect("foreign writer still locked"));
    assert_eq!(
        fs::read(&journal).expect("unchanged foreign journal"),
        intact
    );
    foreign
        .release_managed_agents(timeout)
        .expect("release foreign writer");

    let mut torn = intact.clone();
    torn.extend([0; 3]);
    fs::write(&journal, &torn).expect("add torn tail");
    assert!(matches!(
        historical.recover(),
        Err(AgentStoreError::Persistence(
            PersistenceAdmissionError::Lifecycle(_)
        ))
    ));
    assert!(!agent_is_locked(temp.path(), agent_id.as_str()).expect("rejected lock released"));
    assert_eq!(fs::read(&journal).expect("untouched replacement"), torn);

    let recovered = prepare(&store, replacement)
        .recover()
        .expect("independent prepare can reuse the registry slot and lock");
    store.install_recovered_agent(recovered).expect("install");
    assert_eq!(fs::read(&journal).expect("repaired replacement"), intact);
}

/// Exact facts survive disposal of replay records and retain the first tool
/// declaration, including its item position, instead of recovery's last winner.
#[test]
fn managed_history_facts_do_not_depend_on_resident_records() {
    let agent_id = AgentId::parse("history-facts").expect("agent id");
    let records = vec![
        history_record(0, started_event(&agent_id)),
        history_record(1, history_response(&agent_id, "prompt-12")),
        history_record(2, history_response(&agent_id, "prompt-3")),
    ];
    let mut history = AgentHistory::from_records(records.clone());
    let call_id = tau_proto::ToolCallId::new("repeated-call");
    let expected_ref = tau_proto::ToolCallRef {
        declaration: records[1].observation_id,
        item_index: 1,
    };
    assert_eq!(history.tool_declarations[&call_id], expected_ref);
    assert_eq!(
        AgentHistory::tool_declaration_in(&records, &call_id),
        Some(expected_ref)
    );
    let encoded = history.encoded_event_bytes;
    history.evict_before(history.accepted_count);
    let appended = history_record(3, history_response(&agent_id, "prompt-15"));
    let measured = managed_agent_encoded_event_bytes(std::slice::from_ref(&appended));
    history.push(appended, measured);
    assert_eq!(history.first_record.as_ref(), records.first());
    assert_eq!(history.accepted_count, 4);
    assert_eq!(history.next_prompt_index, 16);
    assert_eq!(history.tool_declarations[&call_id], expected_ref);
    assert_eq!(history.encoded_event_bytes, encoded + measured);
    assert_eq!(history.records.len(), 1);

    let temp = tempfile::tempdir().expect("temporary root");
    let mut store = AgentStore::read_only(temp.path());
    store.managed_projections.insert(
        agent_id.clone(),
        ManagedAgentProjection {
            origin: AgentJournalOrigin::ExistingPrepared,
            tree: AgentTree::from_events(agent_id.clone(), &[]),
            summary: AgentSummary::default(),
            history,
        },
    );
    assert!(store.agent_has_committed_identity(&agent_id));
    assert_eq!(
        store.agent_started_role(agent_id.as_str()).expect("role"),
        Some("engineer".into())
    );
    assert_eq!(
        store
            .loaded_agent_creation(&agent_id)
            .expect("creation")
            .0
            .role,
        "engineer"
    );
    assert!(matches!(
        store.agent_creation_facts(&agent_id, facts_budget(MAX_RECORD_BYTES, u64::MAX)),
        Ok(AgentCreationFacts::Available { role, .. }) if role == "engineer"
    ));
    assert_eq!(
        store.loaded_agent_creation_record(&agent_id),
        records.first()
    );
    assert_eq!(store.loaded_agent_record_count(&agent_id), Some(4));
    assert_eq!(store.loaded_next_prompt_index(&agent_id), Some(16));
    assert_eq!(
        store.loaded_tool_declaration_ref(&agent_id, &call_id),
        Some(expected_ref)
    );
}

/// Every historical prompt-id family and unstarted successor reservation
/// participates in collision avoidance, while malformed numeric suffixes are
/// ignored and the maximum u64 saturates.
#[test]
fn managed_history_prompt_cursor_covers_all_id_families() {
    let agent_id = AgentId::parse("history-cursor").expect("agent id");
    let prompt = |id: &str| {
        Event::AgentPromptStarted(tau_proto::AgentPromptStarted {
            compaction_recall_blob: None,
            agent_prompt_id: id.parse().expect("prompt id"),
            agent_id: agent_id.clone(),
            session_id: "session".parse().expect("session id"),
            model: "test/model".into(),
            model_params: None,
            outer_turn_id: None,
            operation: tau_proto::PromptOperation::Inference,
            originator: Default::default(),
            ctx_id: None,
        })
    };
    let dispatch = Event::AgentInferenceDispatchStarted(tau_proto::AgentInferenceDispatchStarted {
        agent_id: agent_id.clone(),
        transaction_id: None,
        agent_prompt_id: "dispatch-30".parse().expect("prompt id"),
        through: tau_proto::AgentHead::Root,
        model: "test/model".into(),
        operation: tau_proto::PromptOperation::Inference,
        activation_cut: tau_proto::AgentHead::Root,
        output_length_continuation: None,
    });
    let compact =
        Event::AgentStandaloneCompactionStarted(tau_proto::AgentStandaloneCompactionStarted {
            agent_id: agent_id.clone(),
            transaction_id: tau_proto::CompactionTransactionId::parse("transaction-40")
                .expect("transaction"),
            compact_prompt_id: "compact-900".parse().expect("prompt id"),
            cut: tau_proto::AgentHead::Root,
            resume_through: None,
            model: "test/model".into(),
            operation: tau_proto::PromptOperation::Inference,
            originator: Default::default(),
            supersedes: None,
            trigger: tau_proto::StandaloneCompactionTrigger::Manual,
        });
    let mut failed = tau_proto::AgentStandaloneCompactionFailed {
        agent_id: agent_id.clone(),
        transaction_id: tau_proto::CompactionTransactionId::parse("ct-40").expect("transaction"),
        cut: tau_proto::AgentHead::Root,
        reason: tau_proto::StandaloneCompactionFailureReason::OutputLengthExceeded,
        resume_through: None,
        context_retreat: None,
        output_length_continuation: Some(tau_proto::LocalSummaryContinuationPlan {
            transaction_id: tau_proto::CompactionTransactionId::parse("ct-50")
                .expect("transaction"),
            compact_prompt_id: "ap-history-cursor-50".parse().expect("prompt"),
        }),
        error_category: None,
        incomplete_response: None,
    };
    let length = Event::AgentStandaloneCompactionFailed(failed.clone());
    failed.reason = tau_proto::StandaloneCompactionFailureReason::ContextWindowExceeded;
    failed.output_length_continuation = None;
    failed.context_retreat = Some(tau_proto::ContextRetreatPlan {
        transaction_id: tau_proto::CompactionTransactionId::parse("ct-60").expect("transaction"),
        compact_prompt_id: "ap-history-cursor-60".parse().expect("prompt"),
        cut: tau_proto::AgentHead::Root,
        roll_through: tau_proto::AgentHead::Root,
        model: "test/model".into(),
        originator: Default::default(),
        resume_through: None,
    });
    let mut history = AgentHistory::default();
    for (index, event) in [
        prompt("prompt-10"),
        history_response(&agent_id, "response-20"),
        dispatch,
        compact,
        length,
        Event::AgentStandaloneCompactionFailed(failed),
        Event::ProviderAttemptFailed(tau_proto::ProviderAttemptFailed {
            dispatch_to_first_semantic_us: None,
            agent_id: agent_id.clone(),
            agent_prompt_id: "attempt-65".parse().expect("prompt"),
            retry: tau_proto::ProviderRetryPlan {
                incomplete_thinking: false,
                episode_id: "attempt-65".parse().expect("episode"),
                successor_agent_prompt_id: "reserved-70".parse().expect("successor"),
                failed_attempts: 1,
                previous_delay_millis: 10_000,
                current_delay_millis: 10_000,
                category: tau_proto::ProviderRetryCategory::Transport,
                delay_millis: 10_000,
                not_before_unix_millis: 20_000,
            },
            error: None,
            usage: None,
            estimated_api_cost_rates: None,
            estimated_api_cost_increment: None,
            backend: None,
            provider_response_id: None,
            ws_pool_delta: None,
        }),
    ]
    .into_iter()
    .enumerate()
    {
        history.push(history_record(index as u64, event), 0);
        assert_eq!(history.next_prompt_index, (index as u64 + 1) * 10 + 1);
        assert_eq!(
            AgentHistory::next_prompt_index_in(
                &history.records.iter().cloned().collect::<Vec<_>>()
            ),
            history.next_prompt_index
        );
    }
    history.evict_before(7);
    assert_eq!(history.next_prompt_index, 71);
    history.push(history_record(7, prompt("prompt-not_numeric")), 0);
    assert_eq!(history.next_prompt_index, 71);
    history.push(history_record(8, prompt("prompt-18446744073709551615")), 0);
    assert_eq!(history.next_prompt_index, u64::MAX);
    history.push(history_record(9, prompt("prompt-2")), 0);
    assert_eq!(history.next_prompt_index, u64::MAX);
}

/// Both canonical terminal carriers reserve an automatic transaction even when
/// no start follows. Eviction must not forget it, nor may a lower or nonnumeric
/// reservation hide the ordinary prompt's numeric suffix.
#[test]
fn managed_history_cursor_preserves_automatic_terminal_reservations() {
    let agent_id = AgentId::parse("automatic-cursor").expect("agent");
    let mut history = AgentHistory::default();
    for (seq, (canceled, prompt, transaction, expected)) in [
        (false, "ap-1", "ct-10", 11),
        (true, "ap-2", "ct-20", 21),
        (false, "ap-30", "ct-3", 31),
        (true, "ap-40", "ct-nonnumeric", 41),
        (false, "ap-5", "ct-18446744073709551615", u64::MAX),
    ]
    .into_iter()
    .enumerate()
    {
        let decision = Some(tau_proto::AutomaticCompactionDecision {
            transaction_id: tau_proto::CompactionTransactionId::parse(transaction)
                .expect("transaction"),
            outer_turn_id: "ot-test".parse().expect("turn"),
            model: "test/model".into(),
            threshold: tau_proto::TokenCount::new(100),
            evidence: None,
        });
        let event = if canceled {
            Event::AgentPromptTerminated(tau_proto::AgentPromptTerminated {
                agent_id: agent_id.clone(),
                agent_prompt_id: prompt.parse().expect("prompt"),
                reason: tau_proto::AgentPromptTerminationReason::Canceled,
                originator: Default::default(),
                automatic_compaction_decision: decision,
            })
        } else {
            let Event::ProviderResponseFinished(mut response) = history_response(&agent_id, prompt)
            else {
                unreachable!("response fixture")
            };
            response.automatic_compaction_decision = decision;
            Event::ProviderResponseFinished(response)
        };
        history.push(history_record(seq as u64, event), 0);
        assert_eq!(history.next_prompt_index, expected);
        assert_eq!(
            AgentHistory::next_prompt_index_in(
                &history.records.iter().cloned().collect::<Vec<_>>()
            ),
            expected
        );
        history.evict_before(seq as u64 + 1);
        assert!(history.records.is_empty());
        assert_eq!(history.next_prompt_index, expected);
    }
}

/// An invalid append cannot leak declaration or cursor facts, and successful
/// raw message appends advance the same accepted count used by structured
/// appends.
#[test]
fn managed_history_facts_follow_only_committed_replacements() {
    let temp = tempfile::tempdir().expect("temporary root");
    let agent_id = AgentId::parse("history-admission").expect("agent id");
    let call_id = tau_proto::ToolCallId::new("repeated-call");
    let mut store = AgentStore::open_fixture(temp.path()).expect("store");
    store
        .append_agent_event(agent_id.as_str(), None, started_event(&agent_id))
        .expect("creation");
    let creation = store.loaded_agent_creation_record(&agent_id).cloned();
    let error = store
        .append_agent_event_at(
            agent_id.as_str(),
            None,
            AgentEventParent::Under(NodeId::new(999)),
            history_response(&agent_id, "rejected-90"),
            UnixMicros::new(10),
        )
        .expect_err("invalid parent");
    assert!(matches!(error, AgentStoreError::InvalidEvent { .. }));
    assert_eq!(
        store.loaded_agent_creation_record(&agent_id),
        creation.as_ref()
    );
    assert_eq!(store.loaded_agent_record_count(&agent_id), Some(1));
    assert_eq!(store.loaded_next_prompt_index(&agent_id), Some(0));
    assert_eq!(store.loaded_tool_declaration_ref(&agent_id, &call_id), None);
    store
        .append_agent_event(
            agent_id.as_str(),
            None,
            injected_message_event(&agent_id, "accepted".into()),
        )
        .expect("accepted append");
    assert_eq!(store.loaded_agent_record_count(&agent_id), Some(2));
    store
        .append_agent_message_fact_at(
            agent_id.as_str(),
            None,
            Event::MessageDelivered(tau_proto::MessageDelivered::new(
                tau_proto::MessagePublisherId::parse("history-test").expect("publisher"),
                MessageAgentTarget::new(agent_id.as_str()),
                tau_proto::MessageFactId::new("message"),
                tau_proto::MessageParty {
                    stable_id: "sender".into(),
                    display_name: None,
                    sender_auth: None,
                    sender_trust: None,
                },
                None,
                "accepted raw fact",
            )),
            UnixMicros::new(12),
        )
        .expect("raw message append");
    assert_eq!(store.loaded_agent_record_count(&agent_id), Some(3));
    let records = store.agent_events(agent_id.as_str()).expect("records");
    let replay = AgentHistory::from_records(records);
    assert_eq!(
        store.loaded_agent_record_count(&agent_id),
        Some(replay.accepted_count)
    );
    assert_eq!(
        store.loaded_next_prompt_index(&agent_id),
        Some(replay.next_prompt_index)
    );
    drop(store);
    let owner = Arc::new(
        SemanticPersistenceOwner::new(crate::PersistenceCapacity {
            max_frames: 1,
            ..Default::default()
        })
        .expect("bounded owner"),
    );
    let mut store = AgentStore::open_managed(temp.path(), owner).expect("managed store");
    store
        .prepare_existing_agent(agent_id.as_str())
        .expect("prepare");
    let held = store.persistence_leases[&agent_id]
        .try_reserve_frame()
        .expect("hold sole permit");
    let error = store
        .append_agent_event(
            agent_id.as_str(),
            None,
            history_response(&agent_id, "capacity-rejected-99"),
        )
        .expect_err("no frame capacity");
    assert!(matches!(
        error,
        AgentStoreError::Persistence(PersistenceAdmissionError::Full)
    ));
    assert_eq!(store.loaded_agent_record_count(&agent_id), Some(3));
    assert_eq!(store.loaded_next_prompt_index(&agent_id), Some(0));
    assert_eq!(store.loaded_tool_declaration_ref(&agent_id, &call_id), None);
    drop(held);
}

/// A history above the old permanent admission ceiling must still accept a
/// multi-megabyte terminal under the unchanged pool, without copying old text.
/// Pointer identity proves resident payloads stay put; cold replay proves that
/// eliminating the replacement did not lose the terminal or advance twice.
#[test]
fn long_history_accepts_large_terminal_without_copying_prior_payloads() {
    let temp = tempfile::tempdir().expect("tempdir");
    let agent_id = AgentId::parse("long-history").expect("agent id");
    let mut store = AgentStore::open_fixture(temp.path()).expect("store");
    store
        .append_agent_event(agent_id.as_str(), None, started_event(&agent_id))
        .expect("create");
    for _ in 0..56 {
        store
            .append_agent_event(
                agent_id.as_str(),
                None,
                injected_message_event(&agent_id, "x".repeat(1024 * 1024)),
            )
            .expect("history");
    }
    let payload_ptr =
        |store: &AgentStore| match &store.managed_projections[&agent_id].history.records[1].event {
            Event::AgentUserMessageInjected(message) => message.text.as_ptr(),
            _ => unreachable!("seeded input"),
        };
    let before = payload_ptr(&store);
    let Event::ProviderResponseFinished(mut response) =
        history_response(&agent_id, "large-terminal")
    else {
        unreachable!("response fixture")
    };
    response.stop_reason = tau_proto::ProviderStopReason::EndTurn;
    response.output_items = vec![tau_proto::ContextItem::Message(tau_proto::MessageItem {
        provider_content: Vec::new(),
        role: tau_proto::ContextRole::Assistant,
        content: vec![tau_proto::ContentPart::Text {
            text: "y".repeat(3 * 1024 * 1024),
        }],
        phase: None,
        responses_raw_json: None,
    })];
    store
        .append_agent_event(
            agent_id.as_str(),
            None,
            Event::ProviderResponseFinished(response),
        )
        .expect("large terminal fits incremental ownership");
    store
        .append_agent_event(
            agent_id.as_str(),
            None,
            Event::AgentDisplayNameSet(tau_proto::AgentDisplayNameSet {
                agent_id: agent_id.clone(),
                display_name: "complete".into(),
            }),
        )
        .expect("small append remains admissible");
    assert_eq!(
        payload_ptr(&store),
        before,
        "old payload must not be cloned"
    );
    assert_eq!(store.loaded_agent_record_count(&agent_id), Some(59));
    let head = store.agent(agent_id.as_str()).expect("agent").head();
    drop(store);
    let cold = AgentStore::open(temp.path()).expect("cold store");
    let tree = cold.agent(agent_id.as_str()).expect("cold agent");
    assert_eq!(tree.head(), head);
    assert_eq!(tree.next_event_seq().get(), 59);
    assert_eq!(tree.display_name(), Some("complete"));
}

/// Ciborium formats ModelId into a temporary String even when its output goes
/// to a counting writer. Reject that scratch before size counting, then permit
/// the same prompt with a small identifier without consuming its sequence.
#[test]
fn large_model_identifier_reserves_formatting_before_size_counting() {
    let temp = tempfile::tempdir().expect("tempdir");
    let agent_id = AgentId::parse("model-scratch").expect("agent");
    {
        let mut fixture = AgentStore::open_fixture(temp.path()).expect("fixture");
        fixture
            .append_agent_event(agent_id.as_str(), None, started_event(&agent_id))
            .expect("seed");
    }
    let owner = Arc::new(
        SemanticPersistenceOwner::new(crate::PersistenceCapacity {
            max_bytes: 2 * 1024 * 1024,
            ..Default::default()
        })
        .expect("owner"),
    );
    let mut store = AgentStore::open_managed(temp.path(), owner.clone()).expect("store");
    store
        .prepare_existing_agent(agent_id.as_str())
        .expect("prepare");
    let prompt = |model| {
        Event::AgentInferenceDispatchStarted(tau_proto::AgentInferenceDispatchStarted {
            agent_prompt_id: "formatting-prompt".parse().expect("prompt"),
            agent_id: agent_id.clone(),
            transaction_id: None,
            through: tau_proto::AgentHead::Root,
            model,
            operation: tau_proto::PromptOperation::Inference,
            activation_cut: tau_proto::AgentHead::Root,
            output_length_continuation: None,
        })
    };
    let baseline = owner.ledger_for_test();
    let large = prompt(format!("provider/{}", "m".repeat(1024 * 1024)).into());
    assert!(
        crate::semantic_persistence::fold_memory::serialization_scratch(&large) > 4 * 1024 * 1024
    );
    assert!(matches!(
        store.append_agent_event(agent_id.as_str(), None, large),
        Err(AgentStoreError::Persistence(
            PersistenceAdmissionError::Full
        ))
    ));
    let pressure = owner
        .drain_operational_status()
        .capacity_full
        .expect("initial scratch pressure");
    assert_eq!(
        pressure.usage.frames, 0,
        "initial reservation rejection releases the count before reporting; an extension failure would still hold it"
    );
    assert_eq!(owner.ledger_for_test(), baseline);
    assert_eq!(store.loaded_agent_record_count(&agent_id), Some(1));
    store
        .append_agent_event(agent_id.as_str(), None, prompt("provider/model".into()))
        .expect("small retry");
    owner
        .release(&store.managed_persistence_leases(), Duration::from_secs(2))
        .expect("durable");
    drop(store);
    let cold = AgentStore::open(temp.path()).expect("cold");
    let records = cold.agent_events(agent_id.as_str()).expect("replay");
    assert_eq!(records.len(), 2);
    assert_eq!(records[1].seq, PersistedAgentEventSeq::new(1));
}

/// Normal-build inspection state rejects lock/repair mutation without
/// artifacts.
#[test]
fn read_only_agent_store_rejects_recovery_without_mutation() {
    let temp = tempfile::tempdir().expect("temporary root");
    let root = temp.path().join("agents");
    let mut store = AgentStore::read_only(&root);
    let error = store
        .lock_and_recover_agent("missing-agent")
        .expect_err("read-only recovery rejects");
    assert!(error.to_string().contains("unavailable"));
    assert!(!root.exists());
}

fn facts_budget(max_record_bytes: u64, remaining_bytes: u64) -> AgentCreationFactsBudget {
    AgentCreationFactsBudget {
        max_record_bytes,
        remaining_bytes,
    }
}

/// An invalid parent wins over a record-only V1 owner overlap, and each
/// rejected append leaves the journal and cached tree untouched while replay
/// still rejects the corrupted overlap.
#[test]
fn overlapping_v1_owner_append_rejects_before_mutation() {
    let temp = tempfile::tempdir().expect("tempdir");
    let agent_id = AgentId::parse("v1-overlap").expect("agent id");
    let mut store = AgentStore::open_fixture(temp.path()).expect("durable store");
    store
        .append_agent_event(
            agent_id.as_str(),
            None,
            Event::AgentUserMessageInjected(tau_proto::AgentUserMessageInjected {
                discovery_context: None,
                agent_id: agent_id.clone(),
                text: "H".to_owned(),
                inference_activation: true,
                message_class: Default::default(),
            }),
        )
        .expect("seed head");
    let checkpoint = |prompt: &str| {
        Event::AgentInferenceDispatchStarted(tau_proto::AgentInferenceDispatchStarted {
            agent_id: agent_id.clone(),
            transaction_id: None,
            agent_prompt_id: tau_proto::AgentPromptId::parse(prompt).expect("prompt id"),
            through: tau_proto::AgentHead::Node(NodeId::new(0)),
            model: "provider/model".into(),
            operation: tau_proto::PromptOperation::Inference,
            activation_cut: tau_proto::AgentHead::Root,
            output_length_continuation: None,
        })
    };
    store
        .append_agent_event_at(
            agent_id.as_str(),
            None,
            AgentEventParent::Under(NodeId::new(0)),
            checkpoint("ap-first"),
            UnixMicros::new(1),
        )
        .expect("first owner");
    let before = store.agent_events(agent_id.as_str()).expect("events");
    let before_tree = store.agent(agent_id.as_str()).expect("tree").clone();
    let journal = temp.path().join(agent_id.as_str()).join("events.cbor");
    let before_bytes = fs::read(&journal).expect("journal bytes");
    let parent_error = store
        .append_agent_event_at(
            agent_id.as_str(),
            None,
            AgentEventParent::Under(NodeId::new(99)),
            checkpoint("ap-invalid-parent"),
            UnixMicros::new(2),
        )
        .expect_err("unknown parent must win over owner overlap");
    assert!(
        parent_error
            .to_string()
            .contains("parent referenced unknown node_id"),
        "event validation must retain precedence over record-only validation"
    );
    assert_eq!(
        store.agent_events(agent_id.as_str()).expect("events"),
        before
    );
    assert_eq!(store.agent(agent_id.as_str()).expect("tree"), &before_tree);
    assert_eq!(fs::read(&journal).expect("journal bytes"), before_bytes);
    let error = store
        .append_agent_event_at(
            agent_id.as_str(),
            None,
            AgentEventParent::Under(NodeId::new(0)),
            checkpoint("ap-second"),
            UnixMicros::new(2),
        )
        .expect_err("overlap must reject");
    assert!(matches!(error, AgentStoreError::InvalidEvent { .. }));
    assert_eq!(
        store.agent_events(agent_id.as_str()).expect("events"),
        before
    );
    assert_eq!(store.agent(agent_id.as_str()).expect("tree"), &before_tree);
    assert_eq!(fs::read(&journal).expect("journal bytes"), before_bytes);
    drop(store);
    let mut reopened = AgentStore::open_fixture(temp.path()).expect("reopen store");
    reopened
        .lock_and_recover_agent(agent_id.as_str())
        .expect("clean reopen");
    assert_eq!(
        reopened.agent_events(agent_id.as_str()).expect("events"),
        before
    );
    let mut overlapping_replay = before.clone();
    overlapping_replay.push(PersistedAgentEvent {
        trace_origin: None,
        observation_id: tau_proto::ObservationId::from_bytes([9; 16]),
        seq: PersistedAgentEventSeq::new(2),
        source: None,
        event: checkpoint("ap-replay-overlap"),
        parent: AgentEventParent::Under(NodeId::new(0)),
        fold_semantics: AgentJournalFoldSemantics::InferenceDeferredInputV1,
        recorded_at: UnixMicros::new(3),
    });
    assert!(
        AgentTree::try_from_events(agent_id, &overlapping_replay).is_err(),
        "cold replay must reject overlapping marked owners"
    );
}

/// A store-wide memory-only policy keeps unexpected agent activity replayable
/// without consulting or creating its supplied durable root.
#[test]
fn memory_only_store_never_touches_durable_root() {
    let temp = tempfile::tempdir().expect("tempdir");
    let agents_dir = temp.path().join("state/agents");
    let seeded_agent_dir = agents_dir.join("seeded-agent");
    fs::create_dir_all(&seeded_agent_dir).expect("seed durable agent root");
    let seeded_journal = seeded_agent_dir.join("events.cbor");
    fs::write(&seeded_journal, b"seeded durable bytes").expect("seed durable journal");
    let mut store = AgentStore::open_memory_only(&agents_dir);
    let agent_id = AgentId::parse("agent-1").expect("agent id");
    assert!(!store.agent_id_is_reserved(agent_id.as_str()));
    assert!(!store.agent_id_is_reserved("seeded-agent"));
    assert!(
        store
            .lock_and_recover_agent("seeded-agent")
            .expect("memory-only recovery is process-local")
            .is_none()
    );

    store
        .append_agent_event(agent_id.as_str(), None, started_event(&agent_id))
        .expect("creation appends in memory");
    store
        .append_agent_event(
            agent_id.as_str(),
            None,
            display_name_event(&agent_id, "preview"),
        )
        .expect("projection appends in memory");
    assert_eq!(
        store
            .agent_events(agent_id.as_str())
            .expect("memory replay")
            .len(),
        2
    );
    assert_eq!(
        store.agent(&agent_id).and_then(AgentTree::display_name),
        Some("preview")
    );
    assert_eq!(
        fs::read(&seeded_journal).expect("seed remains readable"),
        b"seeded durable bytes"
    );
    assert!(!seeded_agent_dir.join("lock").exists());
    assert!(!agents_dir.join(agent_id.as_str()).exists());
}

/// Managed role lookup clones only the creation role rather than the retained
/// owned-payload suffix.
#[test]
fn managed_agent_started_role_ignores_retained_history_suffix() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut store = AgentStore::open_fixture(temp.path()).expect("store opens");
    let agent_id = AgentId::parse("managed-role").expect("agent id");
    store
        .append_agent_event(agent_id.as_str(), None, started_event(&agent_id))
        .expect("creation appends");
    store
        .append_agent_event(
            agent_id.as_str(),
            None,
            injected_message_event(&agent_id, "x".repeat(1024 * 1024)),
        )
        .expect("owned payload appends");

    assert_eq!(
        store
            .agent_started_role(agent_id.as_str())
            .expect("role lookup"),
        Some("engineer".to_owned())
    );
}

/// Cold preparation keeps one authoritative tree, preserves accepted history
/// across appends, and leaves no stale loaded tree after release. Eager
/// fixtures exercise transfer of an inspection tree as well as ordinary managed
/// recovery.
#[test]
fn restored_managed_agent_retains_only_authoritative_tree() {
    for eager_fixture in [false, true] {
        let temp = tempfile::tempdir().expect("tempdir");
        let agent_id = AgentId::parse("single-restored-tree").expect("agent id");
        let accepted = {
            let mut writer = AgentStore::open_fixture(temp.path()).expect("writer");
            for event in [
                started_event(&agent_id),
                injected_message_event(&agent_id, "retained history".repeat(1024)),
                display_name_event(&agent_id, "before recovery"),
            ] {
                writer
                    .append_agent_event(agent_id.as_str(), None, event)
                    .expect("seed history");
            }
            writer
                .agent_events(agent_id.as_str())
                .expect("seed records")
        };
        let mut store = if eager_fixture {
            AgentStore::open_fixture(temp.path()).expect("eager fixture")
        } else {
            let owner = path_std_sync::Arc::new(
                SemanticPersistenceOwner::new(Default::default()).expect("owner"),
            );
            AgentStore::open_managed(temp.path(), owner).expect("managed store")
        };
        store
            .prepare_existing_agent(agent_id.as_str())
            .expect("recover agent");
        store
            .prepare_existing_agent(agent_id.as_str())
            .expect("preparation is idempotent");
        assert!(!store.agents.contains_key(&agent_id));
        assert_eq!(store.managed_projections.len(), 1);
        assert_eq!(
            store
                .agent_events(agent_id.as_str())
                .expect("recovered records"),
            accepted
        );
        let tree = &store.managed_projections[&agent_id].tree;
        assert!(std::ptr::eq(
            store
                .agent(agent_id.as_str())
                .expect("recovered agent projection exists"),
            tree
        ));
        assert!(std::ptr::eq(store.agents()[0], tree));
        assert_eq!(tree.display_name(), Some("before recovery"));
        assert_eq!(
            store.agent_started_role(agent_id.as_str()).expect("role"),
            Some("engineer".to_owned())
        );

        store
            .append_agent_event(
                agent_id.as_str(),
                None,
                display_name_event(&agent_id, "after recovery"),
            )
            .expect("append to recovered projection");
        assert!(!store.agents.contains_key(&agent_id));
        assert_eq!(
            store
                .agent(agent_id.as_str())
                .expect("recovered agent projection exists")
                .display_name(),
            Some("after recovery")
        );
        assert!(matches!(
            store
                .agent_creation_facts(&agent_id, facts_budget(256 * 1024, 4 * 1024 * 1024))
                .expect("roster facts"),
            AgentCreationFacts::Available {
                display_name: Some(display_name),
                ..
            } if display_name == "after recovery"
        ));
        let updated = store
            .agent_events(agent_id.as_str())
            .expect("updated records");
        assert_eq!(&updated[..accepted.len()], accepted.as_slice());
        assert_eq!(updated.len(), accepted.len() + 1);
        store
            .release_managed_agents(Duration::from_secs(2))
            .expect("release drains accepted records");
        assert!(store.agent(agent_id.as_str()).is_none());
        assert!(store.agents().is_empty());
        assert!(store.managed_projections.is_empty());
        assert_eq!(
            store.agent_events(agent_id.as_str()).expect("disk replay"),
            updated
        );
        assert_eq!(
            store
                .load_agent(agent_id.as_str())
                .expect("explicit reload")
                .expect("explicit reload returns the persisted agent")
                .display_name(),
            Some("after recovery")
        );
        assert!(!store.agents.contains_key(&agent_id));
        assert_eq!(
            store
                .agent_events(agent_id.as_str())
                .expect("reloaded records"),
            updated
        );
        let reader = AgentStore::open(temp.path()).expect("read-only inspection");
        assert_eq!(
            reader
                .agent(agent_id.as_str())
                .expect("read-only projection exists")
                .display_name(),
            Some("after recovery")
        );
        assert_eq!(
            reader
                .agent_events(agent_id.as_str())
                .expect("cold records"),
            updated
        );
    }
}

/// Newly reserved agents and cold-restored agents expose no loaded tree after
/// their managed generation is released; durable records remain replayable.
#[test]
fn fresh_managed_agent_release_leaves_no_loaded_tree() {
    let temp = tempfile::tempdir().expect("tempdir");
    let owner =
        path_std_sync::Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("owner"));
    let mut store = AgentStore::open_managed(temp.path(), owner).expect("managed store");
    let agent_id = AgentId::parse("fresh-managed-tree").expect("agent id");
    store.reserve_new_agent(agent_id.as_str()).expect("reserve");
    store
        .append_agent_event(agent_id.as_str(), None, started_event(&agent_id))
        .expect("create agent");
    let accepted = store
        .agent_events(agent_id.as_str())
        .expect("accepted records");
    store
        .release_managed_agents(Duration::from_secs(2))
        .expect("release");
    assert!(store.agent(agent_id.as_str()).is_none());
    assert!(store.agents().is_empty());
    assert_eq!(
        store.agent_events(agent_id.as_str()).expect("disk replay"),
        accepted
    );
    assert!(
        store
            .load_agent(agent_id.as_str())
            .expect("reload fresh agent")
            .is_some()
    );
    assert!(!store.agents.contains_key(&agent_id));
}

/// Maintenance removal of a recovered projection cannot expose its older
/// preparation tree; snapshot and explicit replay retain the same records.
#[test]
fn restored_managed_snapshot_leaves_no_stale_loaded_tree() {
    let temp = tempfile::tempdir().expect("tempdir");
    let agent_id = AgentId::parse("snapshot-restored-tree").expect("agent id");
    let accepted = {
        let mut writer = AgentStore::open_fixture(temp.path()).expect("writer");
        writer
            .append_agent_event(agent_id.as_str(), None, started_event(&agent_id))
            .expect("create agent");
        writer
            .agent_events(agent_id.as_str())
            .expect("seed records")
    };
    let owner =
        path_std_sync::Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("owner"));
    let mut store = AgentStore::open_managed(temp.path(), owner).expect("managed store");
    store
        .lock_and_recover_agent(agent_id.as_str())
        .expect("recover");
    let snapshot = store
        .capture_managed_snapshot([agent_id.clone()], Duration::from_secs(2))
        .expect("maintenance snapshot");
    assert!(!store.agents.contains_key(&agent_id));
    assert!(store.agent(agent_id.as_str()).is_none());
    assert!(store.agents().is_empty());
    assert_eq!(
        snapshot
            .records(&agent_id)
            .expect("snapshot records")
            .collect::<Result<Vec<_>, _>>()
            .expect("read snapshot"),
        accepted
    );
    assert_eq!(
        store.agent_events(agent_id.as_str()).expect("disk replay"),
        accepted
    );
    drop(snapshot);
    assert!(
        store
            .load_agent(agent_id.as_str())
            .expect("reload after maintenance")
            .is_some()
    );
    let leases = store.managed_persistence_leases();
    store
        .persistence_owner
        .as_ref()
        .expect("writable store retains persistence ownership")
        .release(&leases, Duration::from_secs(2))
        .expect("group release");
    store.finish_managed_release();
    assert!(store.agent(agent_id.as_str()).is_none());
    assert!(store.agents().is_empty());
    assert!(!store.agents.contains_key(&agent_id));
}

/// Per-agent ephemeral loads never require durable preparation, even when
/// the owning store has a persistence worker and admission is unavailable.
#[test]
fn managed_ephemeral_reads_bypass_worker_preparation() {
    let temp = tempfile::tempdir().expect("tempdir");
    let owner = Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("owner"));
    let mut store = AgentStore::open_managed(temp.path(), owner.clone()).expect("managed store");
    let id = AgentId::parse("ephemeral").expect("id");
    store.mark_agent_ephemeral(&id).expect("mark");
    owner.fail_stop();

    assert!(
        store
            .load_agent(&id)
            .expect("load before creation")
            .is_none()
    );
    assert!(
        store
            .lock_and_recover_agent(&id)
            .expect("recover before creation")
            .is_none()
    );
    store
        .append_agent_event(&id, None, started_event(&id))
        .expect("create in memory");
    let next = store.agent(&id).expect("live tree").next_event_seq();
    assert_eq!(
        store
            .load_agent(&id)
            .expect("load")
            .expect("tree")
            .next_event_seq(),
        next
    );
    assert_eq!(
        store
            .lock_and_recover_agent(&id)
            .expect("recover")
            .expect("tree")
            .next_event_seq(),
        next
    );
    assert!(!store.agent_dir(&id).exists());
}

/// Explicit release keeps exact warm reads without exposing the folded tree.
/// The old capability cannot retire a newly prepared generation.
#[test]
fn individually_released_agent_keeps_only_historical_reads() {
    let temp = tempfile::tempdir().expect("tempdir");
    let agent_id = AgentId::parse("released-worker").expect("agent id");
    let mut store = AgentStore::open_fixture(temp.path()).expect("store");
    store
        .append_agent_event(agent_id.as_str(), None, started_event(&agent_id))
        .expect("creation");
    store
        .append_agent_event(
            agent_id.as_str(),
            None,
            Event::AgentDisplayNameSet(tau_proto::AgentDisplayNameSet {
                agent_id: agent_id.clone(),
                display_name: "Latest worker name".to_owned(),
            }),
        )
        .expect("name");
    let main_id: AgentId = "review-main".parse().expect("main");
    let source = tau_proto::PeerMessageReviewReference {
        main_agent_id: main_id.clone(),
        durable_event_seq: 3,
    };
    for (message_id, sender, sender_session_id, peer_review) in [
        (
            "guidance",
            main_id,
            None,
            tau_proto::PeerMessageReview::Notice {
                source: source.clone(),
                allow: None,
            },
        ),
        (
            "original",
            "review-sender".parse().expect("sender"),
            Some("review-session".parse().expect("session")),
            tau_proto::PeerMessageReview::Released {
                source: source.clone(),
            },
        ),
    ] {
        store
            .append_agent_event(
                agent_id.as_str(),
                None,
                Event::AgentMessageReceived(tau_proto::AgentMessageReceived {
                    peer_address: None,
                    intended_recipient: None,
                    route_request: None,
                    delivery_delay: None,
                    message_id: message_id.parse().expect("message id"),
                    sender_id: sender,
                    sender_session_id,
                    cli_origin: None,
                    recipient_id: agent_id.clone(),
                    kind: tau_proto::AgentMessageKind::Message,
                    watch_provider_status: None,
                    watch_work_status: None,
                    watch_long_wait: None,
                    watch_lifecycle: None,
                    sender_notice: None,
                    recipient_notice: None,
                    peer_review: Some(peer_review),
                    message: "message".to_owned().into(),
                }),
            )
            .expect("worker receipt");
    }
    let Event::ProviderResponseFinished(mut response) =
        history_response(&agent_id, "review-worker-tool-call")
    else {
        unreachable!("response fixture")
    };
    response.output_items.truncate(2);
    store
        .append_agent_event(
            agent_id.as_str(),
            None,
            Event::ProviderResponseFinished(response),
        )
        .expect("tool declaration");
    let tool_id = tau_proto::ToolCallId::new("repeated-call");
    assert!(store.loaded_tool_call_ids().contains(&tool_id));
    let creation = store.loaded_agent_creation_record(&agent_id).cloned();
    assert!(creation.is_some());
    let budget = facts_budget(256 * 1024, 256 * 1024);
    let facts = store
        .agent_creation_facts(&agent_id, budget)
        .expect("facts");
    let role = store.agent_started_role(agent_id.as_str()).expect("role");
    let lease = store.managed_persistence_lease(&agent_id).expect("lease");
    let released = store
        .persistence_owner
        .as_ref()
        .expect("owner")
        .begin_agent_release(&lease, Duration::from_secs(2))
        .expect("begin release")
        .wait()
        .expect("release");
    assert!(
        store
            .existing_agent_preparation(&agent_id)
            .expect("request")
            .recover()
            .is_err(),
        "the store handoff still owns this generation after physical unlock"
    );
    store.finish_released_agent(&released).expect("retire");

    let journal = store.agent_dir(agent_id.as_str()).join("events.cbor");
    let moved = journal.with_extension("hidden");
    fs::rename(&journal, &moved).expect("hide journal from warm reads");
    assert!(store.agent_id_is_reserved(agent_id.as_str()));
    assert!(store.agent_has_committed_identity(&agent_id));
    assert!(!store.has_managed_persistence_lease(&agent_id));
    store.rebuild_loaded_tool_call_ids();
    assert!(store.loaded_tool_call_ids().contains(&tool_id));
    assert!(store.agent(agent_id.as_str()).is_none());
    assert!(store.agents().is_empty());
    assert_eq!(
        store.loaded_agent_creation_record(&agent_id),
        creation.as_ref()
    );
    assert_eq!(store.agent_creation_facts(&agent_id, budget), Ok(facts));
    assert_eq!(
        store.agent_creation_facts(&agent_id, facts_budget(256 * 1024, 1)),
        Err(AgentCreationFactsBudgetExceeded)
    );
    assert_eq!(
        store
            .agent_started_role(agent_id.as_str())
            .expect("warm role"),
        role
    );
    assert_eq!(
        store.worker_peer_review_receipt(&agent_id, &source),
        Some(true)
    );
    assert_eq!(
        store.worker_peer_review_notice(&agent_id, &source),
        Some(true)
    );
    let different_occurrence = tau_proto::PeerMessageReviewReference {
        durable_event_seq: 4,
        ..source.clone()
    };
    assert_eq!(
        store.worker_peer_review_receipt(&agent_id, &different_occurrence),
        Some(false)
    );
    assert_eq!(
        store.worker_peer_review_notice(&agent_id, &different_occurrence),
        Some(false)
    );

    fs::rename(moved, journal).expect("restore journal");
    store
        .prepare_existing_agent(agent_id.as_str())
        .expect("prepare again");
    assert!(matches!(
        store.finish_released_agent(&released),
        Err(AgentStoreError::Persistence(
            PersistenceAdmissionError::StaleLease
        ))
    ));
    assert!(store.has_managed_persistence_lease(&agent_id));
    assert!(store.agent(agent_id.as_str()).is_some());
    store
        .release_managed_agents(Duration::from_secs(2))
        .expect("shutdown");
    assert_eq!(store.worker_peer_review_receipt(&agent_id, &source), None);
    assert_eq!(store.worker_peer_review_notice(&agent_id, &source), None);
}

/// A present managed projection without a creation event returns no role and
/// must not fall through to the durable journal.
#[test]
fn managed_agent_started_role_missing_start_does_not_fall_back() {
    let temp = tempfile::tempdir().expect("tempdir");
    let agent_id = AgentId::parse("managed-missing-start").expect("agent id");
    {
        let mut writer = AgentStore::open_fixture(temp.path()).expect("writer opens");
        writer
            .append_agent_event(agent_id.as_str(), None, started_event(&agent_id))
            .expect("creation appends");
    }
    let owner = path_std_sync::Arc::new(
        crate::SemanticPersistenceOwner::new(Default::default()).expect("persistence owner"),
    );
    let mut store = AgentStore::open_managed(temp.path(), owner).expect("managed store");
    store
        .prepare_existing_agent(agent_id.as_str())
        .expect("existing agent prepares");
    store.managed_projections.insert(
        agent_id.clone(),
        ManagedAgentProjection::empty(agent_id.clone()),
    );

    assert_eq!(
        store
            .agent_started_role(agent_id.as_str())
            .expect("role lookup"),
        None
    );
}

/// Memory-only and non-managed durable role lookup retain the full
/// `agent_events` fallback behavior.
#[test]
fn agent_started_role_preserves_existing_fallbacks() {
    let temp = tempfile::tempdir().expect("tempdir");
    let durable_id = AgentId::parse("durable-role").expect("agent id");
    let no_start_id = AgentId::parse("durable-no-start").expect("agent id");
    {
        let mut writer = AgentStore::open_fixture(temp.path()).expect("writer opens");
        writer
            .append_agent_event(durable_id.as_str(), None, started_event(&durable_id))
            .expect("creation appends");
        writer
            .append_agent_event(
                no_start_id.as_str(),
                None,
                injected_message_event(&no_start_id, "no creation record".to_owned()),
            )
            .expect("non-creation event appends");
    }
    let durable = AgentStore::open(temp.path()).expect("read-only store opens");
    assert_eq!(
        durable
            .agent_started_role(durable_id.as_str())
            .expect("durable role lookup"),
        Some("engineer".to_owned())
    );
    assert_eq!(
        durable
            .agent_started_role(no_start_id.as_str())
            .expect("no-start durable lookup"),
        None
    );

    let ephemeral_id = AgentId::parse("ephemeral-role").expect("agent id");
    let mut ephemeral = AgentStore::open_memory_only(temp.path().join("ephemeral"));
    ephemeral
        .append_agent_event(ephemeral_id.as_str(), None, started_event(&ephemeral_id))
        .expect("memory-only creation appends");
    assert_eq!(
        ephemeral.loaded_agent_started_role(&ephemeral_id),
        Some("engineer")
    );
    assert_eq!(
        ephemeral
            .agent_started_role(ephemeral_id.as_str())
            .expect("memory-only role lookup"),
        Some("engineer".to_owned())
    );

    assert!(matches!(
        durable.agent_started_role("../invalid"),
        Err(AgentStoreError::InvalidAgentId { .. })
    ));
}

/// Managed role projection preserves recovery's first encountered creation even
/// when it is not sequence zero, without broadening committed routing identity.
#[test]
fn managed_history_role_preserves_nonzero_creation_after_recovery() {
    let temp = tempfile::tempdir().expect("temporary root");
    let agent_id = AgentId::parse("historical-late-creation").expect("agent id");
    let directory = temp.path().join(agent_id.as_str());
    fs::create_dir_all(&directory).expect("agent directory");
    File::create(directory.join("lock")).expect("existing agent lock");
    let mut journal = File::create(directory.join("events.cbor")).expect("journal");
    let mut later = started_event(&agent_id);
    if let Event::AgentStarted(started) = &mut later {
        started.role = "later-role".into();
    }
    for record in [
        history_record(0, display_name_event(&agent_id, "before creation")),
        history_record(1, started_event(&agent_id)),
        history_record(2, later),
    ] {
        let mut encoded = Vec::new();
        ciborium::into_writer(&record, &mut encoded).expect("encode history");
        journal
            .write_all(&(encoded.len() as u64).to_le_bytes())
            .expect("frame length");
        journal.write_all(&encoded).expect("frame");
    }
    drop(journal);
    let observer = AgentStore::open_lazy(temp.path()).expect("observer");
    let expected = observer
        .agent_started_role(agent_id.as_str())
        .expect("observed role");
    assert_eq!(expected, Some("engineer".into()));
    let owner = Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("owner"));
    let mut store = AgentStore::open_managed(temp.path(), owner).expect("managed store");
    store
        .prepare_existing_agent(agent_id.as_str())
        .expect("recover historical stream");
    assert_eq!(
        store
            .agent_started_role(agent_id.as_str())
            .expect("managed role"),
        expected
    );
    store
        .managed_projections
        .get_mut(&agent_id)
        .expect("projection")
        .history
        .evict_before(3);
    assert_eq!(
        store.loaded_agent_started_role(&agent_id),
        expected.as_deref()
    );
    assert_eq!(
        store
            .agent_started_role(agent_id.as_str())
            .expect("role without records"),
        expected
    );
    assert!(!store.agent_has_committed_identity(&agent_id));
    assert!(store.loaded_agent_creation_record(&agent_id).is_none());
}

/// Non-managed role lookup validates the complete durable history before
/// exposing an otherwise valid creation role.
#[test]
fn agent_started_role_preserves_non_managed_validation_error() {
    let temp = tempfile::tempdir().expect("tempdir");
    let agent_id = AgentId::parse("invalid-durable-role").expect("agent id");
    let journal_path;
    {
        let mut writer = AgentStore::open_fixture(temp.path()).expect("writer opens");
        writer
            .append_agent_event(agent_id.as_str(), None, started_event(&agent_id))
            .expect("creation appends");
        journal_path = writer.agent_dir(agent_id.as_str()).join("events.cbor");
    }
    let duplicate_start = PersistedAgentEvent {
        trace_origin: None,
        observation_id: tau_proto::ObservationId::from_bytes([9; 16]),
        seq: PersistedAgentEventSeq::new(2),
        source: None,
        event: started_event(&agent_id),
        parent: AgentEventParent::InheritHead,
        fold_semantics: AgentJournalFoldSemantics::CommitOrder,
        recorded_at: UnixMicros::new(43),
    };
    let mut encoded = Vec::new();
    ciborium::into_writer(&duplicate_start, &mut encoded).expect("duplicate start encodes");
    let mut journal = OpenOptions::new()
        .append(true)
        .open(journal_path)
        .expect("journal opens");
    journal
        .write_all(&(encoded.len() as u64).to_le_bytes())
        .expect("frame length appends");
    journal.write_all(&encoded).expect("frame appends");

    let store = AgentStore::open_lazy(temp.path()).expect("lazy store opens");
    let events_error = store
        .agent_events(agent_id.as_str())
        .expect_err("full event load rejects the invalid sequence");
    let role_error = store
        .agent_started_role(agent_id.as_str())
        .expect_err("role lookup preserves the full-load failure");
    assert_eq!(role_error.to_string(), events_error.to_string());
    assert_eq!(
        std::mem::discriminant(&role_error),
        std::mem::discriminant(&events_error)
    );
}

/// Permanent retired-ID tombstones reserve the namespace in discovery and at
/// the durable reservation boundary.
#[test]
fn retired_agent_id_cannot_be_reserved_again() {
    let temp = tempfile::tempdir().expect("tempdir");
    let agents_dir = temp.path().join("agents");
    let agent_id = AgentId::parse("retired-agent").expect("agent id");
    let tombstone = super::retired_agent_tombstone(&agents_dir, &agent_id);
    fs::create_dir_all(tombstone.parent().expect("retired root")).expect("retired root");
    fs::write(&tombstone, []).expect("tombstone");
    let owner = path_std_sync::Arc::new(
        crate::SemanticPersistenceOwner::new(Default::default()).expect("persistence owner"),
    );
    let mut store = AgentStore::open_managed(&agents_dir, owner).expect("managed store");

    assert!(store.agent_id_is_reserved(agent_id.as_str()));
    assert!(matches!(
        store.reserve_new_agent(agent_id.as_str()),
        Err(AgentStoreError::PersistenceConflict { .. })
    ));
    assert!(!agents_dir.join(agent_id.as_str()).exists());
}

/// A dangling tombstone symlink still reserves the stable ID for both durable
/// and ephemeral creation paths.
#[cfg(unix)]
#[test]
fn dangling_retired_tombstone_symlink_reserves_agent_id() {
    let temp = tempfile::tempdir().expect("tempdir");
    let agents_dir = temp.path().join("agents");
    let agent_id = AgentId::parse("dangling-retired").expect("agent id");
    let tombstone = super::retired_agent_tombstone(&agents_dir, &agent_id);
    fs::create_dir_all(tombstone.parent().expect("retired root")).expect("retired root");
    unix_fs::symlink(temp.path().join("missing-target"), &tombstone).expect("dangling tombstone");
    let owner = path_std_sync::Arc::new(
        crate::SemanticPersistenceOwner::new(Default::default()).expect("persistence owner"),
    );
    let mut store = AgentStore::open_managed(&agents_dir, owner).expect("managed store");

    assert!(store.agent_id_is_reserved(agent_id.as_str()));
    assert!(matches!(
        store.reserve_new_agent(agent_id.as_str()),
        Err(AgentStoreError::PersistenceConflict { .. })
    ));
    assert!(matches!(
        store.mark_agent_ephemeral(agent_id.as_str()),
        Err(AgentStoreError::PersistenceConflict { .. })
    ));
}

/// Returns the CBOR payload size of the representative oversized agent record.
fn encoded_record_length(text_len: usize, seq: u64) -> usize {
    let agent_id = AgentId::parse("agent-1").expect("agent id");
    let event = injected_message_event(&agent_id, "x".repeat(text_len));
    let fold_semantics = AgentJournalFoldSemantics::for_new_event(&event);
    let record = PersistedAgentEvent {
        trace_origin: None,
        observation_id: tau_proto::ObservationId::from_bytes([7; 16]),
        seq: PersistedAgentEventSeq::new(seq),
        source: None,
        event,
        parent: AgentEventParent::InheritHead,
        fold_semantics,
        recorded_at: UnixMicros::new(42),
    };
    let mut encoded = Vec::new();
    ciborium::into_writer(&record, &mut encoded).expect("test record encodes");
    encoded.len()
}

/// Builds a message injection whose text can exercise the encoded record bound.
fn injected_message_event(agent_id: &AgentId, text: String) -> Event {
    Event::AgentUserMessageInjected(tau_proto::AgentUserMessageInjected {
        discovery_context: None,
        agent_id: agent_id.clone(),
        text,
        inference_activation: false,
        message_class: Default::default(),
    })
}

/// Produces a message body whose agent record has the requested encoded size.
fn body_for_encoded_length(encoded_length: usize, seq: u64) -> String {
    const PROBE_BODY_BYTES: usize = 1024 * 1024;
    let overhead = encoded_record_length(PROBE_BODY_BYTES, seq) - PROBE_BODY_BYTES;
    let body = "x".repeat(encoded_length - overhead);
    assert_eq!(
        encoded_record_length(body.len(), seq),
        encoded_length,
        "large-record CBOR overhead should remain stable"
    );
    body
}

/// An oversized durable append leaves the journal, cached fold, sequence, and
/// checkpoint unchanged, then permits a retry at the rejected sequence.
#[test]
fn oversized_agent_append_is_atomic() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut store = AgentStore::open_fixture(temp.path()).expect("store opens");
    let agent_id = AgentId::parse("agent-1").expect("agent id");
    store
        .append_agent_event_at(
            agent_id.as_str(),
            None,
            AgentEventParent::InheritHead,
            started_event(&agent_id),
            UnixMicros::new(41),
        )
        .expect("baseline appends");
    let journal_path = store.agent_dir(agent_id.as_str()).join("events.cbor");
    let checkpoint_path = store.agent_dir(agent_id.as_str()).join("meta.json");
    let journal_before = fs::read(&journal_path).expect("baseline journal");
    let checkpoint_before = fs::read(&checkpoint_path).expect("baseline checkpoint");
    let events_before = store
        .agent_events(agent_id.as_str())
        .expect("baseline events");
    let tree_before = store
        .agent(agent_id.as_str())
        .expect("baseline tree")
        .clone();
    let oversized_body = body_for_encoded_length((MAX_RECORD_BYTES + 1) as usize, 1);

    let error = store
        .append_agent_event_at_with_observation_id(
            agent_id.as_str(),
            None,
            AgentEventParent::InheritHead,
            injected_message_event(&agent_id, oversized_body),
            UnixMicros::new(42),
            tau_proto::ObservationId::from_bytes([7; 16]),
        )
        .expect_err("oversized record must fail");
    assert!(matches!(
        error,
        AgentStoreError::RecordTooLarge {
            record_length,
            maximum: MAX_RECORD_BYTES,
            ..
        } if record_length == MAX_RECORD_BYTES + 1
    ));
    assert_eq!(
        fs::read(&journal_path).expect("journal remains"),
        journal_before
    );
    assert_eq!(
        fs::read(&checkpoint_path).expect("checkpoint remains"),
        checkpoint_before
    );
    assert_eq!(
        store
            .agent_events(agent_id.as_str())
            .expect("events remain"),
        events_before
    );
    let tree = store.agent(agent_id.as_str()).expect("tree remains");
    assert_eq!(tree, &tree_before);
    assert_eq!(tree.head(), tree_before.head());
    assert_eq!(tree.next_event_seq(), tree_before.next_event_seq());

    let retry = store
        .append_agent_event_at(
            agent_id.as_str(),
            None,
            AgentEventParent::InheritHead,
            display_name_event(&agent_id, "retry"),
            UnixMicros::new(43),
        )
        .expect("later bounded record appends");
    assert_eq!(retry.seq, PersistedAgentEventSeq::new(1));
    drop(store);

    let mut reopened = AgentStore::open_fixture(temp.path()).expect("reopen store");
    reopened
        .lock_and_recover_agent(agent_id.as_str())
        .expect("replay succeeds");
    assert_eq!(
        reopened
            .agent_events(agent_id.as_str())
            .expect("replayed events"),
        vec![
            events_before[0].clone(),
            PersistedAgentEvent {
                trace_origin: None,
                observation_id: retry.observation_id,
                seq: retry.seq,
                source: None,
                event: display_name_event(&agent_id, "retry"),
                parent: AgentEventParent::InheritHead,
                fold_semantics: AgentJournalFoldSemantics::CommitOrder,
                recorded_at: UnixMicros::new(43),
            },
        ]
    );
}

/// A first durable append creates and locks its missing branch, while later
/// appends reuse that retained ownership and preserve the journal sequence.
#[test]
fn durable_repeated_append_reuses_first_append_branch() {
    let temp = tempfile::tempdir().expect("tempdir");
    let agent_id = AgentId::parse("agent-1").expect("agent id");
    let agent_dir = temp.path().join(agent_id.as_str());
    let mut store = AgentStore::open_fixture(temp.path()).expect("store opens");

    assert!(!agent_dir.exists(), "first append must create the branch");
    store
        .append_agent_event(agent_id.as_str(), None, started_event(&agent_id))
        .expect("first append creates and locks branch");
    assert!(
        agent_dir.join("lock").is_file(),
        "first append creates lock"
    );
    assert!(
        agent_dir.join("events.cbor").is_file(),
        "first append creates journal"
    );

    let second = store
        .append_agent_event(
            agent_id.as_str(),
            None,
            display_name_event(&agent_id, "warm"),
        )
        .expect("warm append reuses retained branch lock");
    assert_eq!(second.seq, PersistedAgentEventSeq::new(1));

    drop(store);
    let mut reopened = AgentStore::open_fixture(temp.path()).expect("reopen store");
    reopened
        .lock_and_recover_agent(agent_id.as_str())
        .expect("replay journal");
    assert_eq!(
        reopened
            .agent_events(agent_id.as_str())
            .expect("replayed events")
            .len(),
        2
    );
}

/// The roster enrichment path reads immutable creation fields and the latest
/// in-memory display projection without scanning transcript history.
#[test]
fn creation_facts_read_valid_first_record() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut store = AgentStore::open_fixture(temp.path()).expect("store opens");
    let agent_id = AgentId::parse("agent-1").expect("agent id");
    store
        .append_agent_event_at(
            agent_id.as_str(),
            None,
            AgentEventParent::InheritHead,
            Event::AgentStarted(tau_proto::AgentStarted {
                creator: Some(tau_proto::AgentCreator::default()),

                agent_id: agent_id.clone(),
                parent_agent: Some(AgentId::parse("parent").expect("parent id")),
                role: "engineer".to_owned(),
                display_name: Some("Initial".to_owned()),
                metadata: Vec::new(),
                ephemeral: false,
            }),
            UnixMicros::new(42),
        )
        .expect("creation appends");
    store
        .append_agent_event_at(
            agent_id.as_str(),
            None,
            AgentEventParent::InheritHead,
            Event::AgentDisplayNameSet(tau_proto::AgentDisplayNameSet {
                agent_id: agent_id.clone(),
                display_name: "Latest".to_owned(),
            }),
            UnixMicros::new(43),
        )
        .expect("name appends");

    let facts = store
        .agent_creation_facts(&agent_id, facts_budget(256 * 1024, 4 * 1024 * 1024))
        .expect("within budget");

    assert!(matches!(
        facts,
        AgentCreationFacts::Available {
            started_at: Some(started_at),
            role,
            display_name: Some(display_name),
            ..
        } if started_at == UnixMicros::new(42)
            && role == "engineer"
            && display_name == "Latest"
    ));
}

/// Cold roster reads reject bad provenance before spending any body budget.
#[test]
fn creation_facts_require_readable_journal_provenance() {
    let temp = tempfile::tempdir().expect("tempdir");
    let id = AgentId::parse("cold").expect("id");
    let dir = prepared_snapshot_generation(temp.path(), &id, 0);
    let store = AgentStore::open_fixture(dir.parent().expect("root")).expect("cold store");
    let marker = dir.join("journal-wire-protocol");
    let facts =
        |remaining| store.agent_creation_facts(&id, facts_budget(MAX_RECORD_BYTES, remaining));
    assert!(matches!(
        facts(u64::MAX),
        Ok(AgentCreationFacts::Available { .. })
    ));
    for value in ["tau-journal-wire 4294967295.0\n", "bad marker"] {
        fs::write(&marker, value).expect("replace marker");
        for remaining in [1, u64::MAX] {
            assert_eq!(
                facts(remaining),
                Ok(AgentCreationFacts::Unreadable { bytes_read: 0 })
            );
        }
    }
    fs::remove_file(marker).expect("legacy");
    assert!(matches!(
        facts(u64::MAX),
        Ok(AgentCreationFacts::Available { .. })
    ));
    assert_eq!(facts(1), Err(AgentCreationFactsBudgetExceeded));
}

/// Missing journals remain categorical rows rather than becoming I/O errors.
#[test]
fn creation_facts_report_missing_journal() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = AgentStore::open_fixture(temp.path()).expect("store opens");
    let agent_id = AgentId::parse("missing").expect("agent id");

    let facts = store
        .agent_creation_facts(&agent_id, facts_budget(256 * 1024, 4 * 1024 * 1024))
        .expect("missing does not consume budget");

    assert_eq!(facts, AgentCreationFacts::Missing);
    assert_eq!(facts.bytes_read(), 0);
}

/// Aggregate roster enrichment fails before allocating a first record that does
/// not fit the caller's remaining budget.
#[test]
fn creation_facts_enforce_aggregate_budget() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut store = AgentStore::open_fixture(temp.path()).expect("store opens");
    let agent_id = AgentId::parse("agent-1").expect("agent id");
    store
        .append_agent_event_at(
            agent_id.as_str(),
            None,
            AgentEventParent::InheritHead,
            Event::AgentStarted(tau_proto::AgentStarted {
                creator: Some(tau_proto::AgentCreator::default()),

                agent_id: agent_id.clone(),
                parent_agent: None,
                role: "engineer".to_owned(),
                display_name: None,
                metadata: Vec::new(),
                ephemeral: false,
            }),
            UnixMicros::new(42),
        )
        .expect("creation appends");

    let result = store.agent_creation_facts(&agent_id, facts_budget(256 * 1024, 1));

    assert_eq!(result, Err(AgentCreationFactsBudgetExceeded));
}

/// In-memory ephemeral creation projections consume the same aggregate budget
/// even though no journal read is needed.
#[test]
fn ephemeral_creation_facts_enforce_aggregate_budget() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut store = AgentStore::open_fixture(temp.path()).expect("store opens");
    let agent_id = AgentId::parse("ephemeral").expect("agent id");
    store
        .mark_agent_ephemeral(agent_id.as_str())
        .expect("mark ephemeral");
    store
        .append_agent_event_at(
            agent_id.as_str(),
            None,
            AgentEventParent::InheritHead,
            Event::AgentStarted(tau_proto::AgentStarted {
                creator: Some(tau_proto::AgentCreator::default()),

                agent_id: agent_id.clone(),
                parent_agent: None,
                role: "engineer".to_owned(),
                display_name: None,
                metadata: Vec::new(),
                ephemeral: true,
            }),
            UnixMicros::new(42),
        )
        .expect("creation appends");

    assert_eq!(
        store.agent_creation_facts(&agent_id, facts_budget(256 * 1024, 1)),
        Err(AgentCreationFactsBudgetExceeded)
    );
}

/// Truncated durable records charge their advertised bounded length so repeated
/// malformed members cannot bypass the aggregate roster budget.
#[test]
fn truncated_creation_records_consume_aggregate_budget() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = AgentStore::open_fixture(temp.path()).expect("store opens");
    let record_length = 256 * 1024_u64;
    let mut remaining = 4 * 1024 * 1024_u64;
    for index in 0..17 {
        let agent_id = AgentId::parse(format!("truncated-{index}")).expect("agent id");
        let dir = store.agent_dir(agent_id.as_str());
        fs::create_dir_all(&dir).expect("agent dir");
        let mut bytes = record_length.to_le_bytes().to_vec();
        bytes.resize(8 + record_length as usize - 1, 0);
        fs::write(dir.join("events.cbor"), bytes).expect("truncated journal");

        let facts = store.agent_creation_facts(&agent_id, facts_budget(record_length, remaining));
        if index < 16 {
            let facts = facts.expect("record fits remaining budget");
            assert_eq!(
                facts,
                AgentCreationFacts::Unreadable {
                    bytes_read: record_length
                }
            );
            remaining = remaining.saturating_sub(facts.bytes_read());
        } else {
            assert_eq!(facts, Err(AgentCreationFactsBudgetExceeded));
        }
    }
}

/// A complete journal frame with a malformed watched-agent status fails strict
/// replay and reports the fixed validation diagnostic without retaining a
/// permissive historical representation.
#[test]
fn strict_replay_rejects_framed_record_with_malformed_watch_work_status() {
    let temp = tempfile::tempdir().expect("tempdir");
    let agent_id = AgentId::parse("agent-1").expect("agent id");
    let journal_path;
    {
        let mut store = AgentStore::open_fixture(temp.path()).expect("store opens");
        store
            .append_agent_event_at(
                agent_id.as_str(),
                None,
                AgentEventParent::InheritHead,
                started_event(&agent_id),
                UnixMicros::new(41),
            )
            .expect("baseline appends");
        journal_path = store.agent_dir(agent_id.as_str()).join("events.cbor");
    }
    let valid = PersistedAgentEvent {
        trace_origin: None,
        observation_id: tau_proto::ObservationId::from_bytes([1_u8; 16]),
        seq: PersistedAgentEventSeq::new(1),
        source: None,
        event: Event::AgentMessageReceived(tau_proto::AgentMessageReceived {
            delivery_delay: None,
            peer_address: None,
            intended_recipient: None,
            route_request: None,
            peer_review: None,
            message_id: tau_proto::AgentMessageId::parse("message-1").expect("message id"),
            sender_id: AgentId::parse("watched-agent").expect("sender id"),
            sender_session_id: None,
            cli_origin: None,
            recipient_id: agent_id.clone(),
            kind: tau_proto::AgentMessageKind::WatchWorkStatus,
            watch_provider_status: None,
            watch_work_status: Some(tau_proto::AgentWatchWorkStatusNotification {
                session_id: tau_proto::SessionId::parse("session-1").expect("session id"),
                subscription_id: "watch-1".to_owned(),
                status_epoch: tau_proto::AgentWorkStatusEpoch::from_raw(1),
                work_status: tau_proto::WorkStatusSnapshot::new(
                    tau_proto::AgentWorkStatusPhase::Working,
                    Some("inspect replay".to_owned()),
                )
                .expect("canonical work status"),
                initial: false,
            }),
            watch_long_wait: None,
            watch_lifecycle: None,
            sender_notice: None,
            recipient_notice: None,
            message: String::new().into(),
        }),
        parent: AgentEventParent::InheritHead,
        fold_semantics: crate::AgentJournalFoldSemantics::CommitOrder,
        recorded_at: UnixMicros::new(42),
    };
    let mut malformed = serde_json::to_value(valid).expect("serialize record value");
    *malformed
        .pointer_mut("/event/payload/watch_work_status/work_status/title")
        .expect("watch-status title field") = serde_json::Value::Null;
    let mut encoded = Vec::new();
    ciborium::into_writer(&malformed, &mut encoded).expect("encode malformed framed record");
    let mut file = OpenOptions::new()
        .append(true)
        .open(&journal_path)
        .expect("open journal");
    file.write_all(&(encoded.len() as u64).to_le_bytes())
        .expect("write frame length");
    file.write_all(&encoded).expect("write complete frame");
    drop(file);

    let error =
        AgentStore::open(temp.path()).expect_err("malformed watch status must fail strict replay");

    assert!(matches!(error, AgentStoreError::Decode { .. }));
    let diagnostic = error.to_string();
    assert!(
        diagnostic.contains("work-status title must be absent"),
        "replay diagnostic must identify the rejected watch-status shape: {diagnostic}"
    );
    assert!(
        diagnostic.len() < 512,
        "replay diagnostic must remain bounded: {diagnostic}"
    );
}

/// Builds a canonical uncertainty report without a retained task title.
fn unknown_work_status_event(agent_id: &AgentId) -> Event {
    Event::AgentMessageReceived(tau_proto::AgentMessageReceived {
        delivery_delay: None,
        peer_address: None,
        intended_recipient: None,
        route_request: None,
        peer_review: None,
        message_id: tau_proto::AgentMessageId::parse("unknown-work-status").expect("message id"),
        sender_id: AgentId::parse("watched-agent").expect("sender id"),
        sender_session_id: None,
        cli_origin: None,
        recipient_id: agent_id.clone(),
        kind: tau_proto::AgentMessageKind::WatchWorkStatus,
        watch_provider_status: None,
        watch_work_status: Some(tau_proto::AgentWatchWorkStatusNotification {
            session_id: tau_proto::SessionId::parse("session-1").expect("session id"),
            subscription_id: "watch-1".to_owned(),
            status_epoch: tau_proto::AgentWorkStatusEpoch::from_raw(1),
            work_status: tau_proto::WorkStatusSnapshot::new(
                tau_proto::AgentWorkStatusPhase::Unknown,
                None,
            )
            .expect("canonical work status"),
            initial: false,
        }),
        watch_long_wait: None,
        watch_lifecycle: None,
        sender_notice: None,
        recipient_notice: None,
        message: String::new().into(),
    })
}

/// Durable append accepts the canonical unknown-without-title work status.
#[test]
fn durable_append_accepts_unknown_watch_work_status_without_title() {
    let temp = tempfile::tempdir().expect("tempdir");
    let agent_id = AgentId::parse("agent-1").expect("agent id");
    let event = unknown_work_status_event(&agent_id);
    let mut store = AgentStore::open_fixture(temp.path()).expect("store opens");
    store
        .append_agent_event_at(
            agent_id.as_str(),
            None,
            AgentEventParent::InheritHead,
            started_event(&agent_id),
            UnixMicros::new(41),
        )
        .expect("baseline appends");

    store
        .append_agent_event_at(
            agent_id.as_str(),
            None,
            AgentEventParent::InheritHead,
            event.clone(),
            UnixMicros::new(42),
        )
        .expect("unknown status without title appends");

    assert_eq!(
        store
            .agent_events(agent_id.as_str())
            .expect("durable events")
            .last()
            .expect("watch status event")
            .event,
        event
    );
}

/// Cold replay accepts and restores the canonical unknown-without-title status.
#[test]
fn cold_replay_restores_unknown_watch_work_status_without_title() {
    let temp = tempfile::tempdir().expect("tempdir");
    let agent_id = AgentId::parse("agent-1").expect("agent id");
    let event = unknown_work_status_event(&agent_id);
    {
        let mut store = AgentStore::open_fixture(temp.path()).expect("store opens");
        store
            .append_agent_event_at(
                agent_id.as_str(),
                None,
                AgentEventParent::InheritHead,
                started_event(&agent_id),
                UnixMicros::new(41),
            )
            .expect("baseline appends");
        store
            .append_agent_event_at(
                agent_id.as_str(),
                None,
                AgentEventParent::InheritHead,
                event.clone(),
                UnixMicros::new(42),
            )
            .expect("unknown status without title appends");
    }

    let mut reopened = AgentStore::open_fixture(temp.path()).expect("cold store opens");
    reopened
        .lock_and_recover_agent(agent_id.as_str())
        .expect("cold replay accepts unknown status without title");
    assert_eq!(
        reopened
            .agent_events(agent_id.as_str())
            .expect("replayed events")
            .last()
            .expect("watch status event")
            .event,
        event
    );
}

/// Builds the immutable first event used by durable append tests.
fn started_event(agent_id: &AgentId) -> Event {
    Event::AgentStarted(tau_proto::AgentStarted {
        creator: Some(tau_proto::AgentCreator::default()),

        agent_id: agent_id.clone(),
        parent_agent: None,
        role: "engineer".to_owned(),
        display_name: None,
        metadata: Vec::new(),
        ephemeral: false,
    })
}

/// Builds one sequence-advancing event used by durable append tests.
fn display_name_event(agent_id: &AgentId, display_name: &str) -> Event {
    Event::AgentDisplayNameSet(tau_proto::AgentDisplayNameSet {
        agent_id: agent_id.clone(),
        display_name: display_name.to_owned(),
    })
}

/// A read-only snapshot of a missing durable agent must fail without creating
/// the requested agent directory or lock file.
#[test]
fn journal_snapshot_does_not_create_missing_paths() {
    let temp = tempfile::tempdir().expect("tempdir");
    let agent_id = AgentId::parse("agent-missing").expect("agent id");

    let error = AgentJournalSnapshot::capture(temp.path(), [agent_id.clone()])
        .expect_err("missing journal must fail");

    assert!(matches!(error, AgentStoreError::JournalMissing { .. }));
    assert!(!temp.path().join(agent_id.as_str()).exists());
}

/// A live writer exposes only its exact checkpoint prefix and remains writable.
#[test]
fn journal_snapshot_uses_lock_held_checkpoint_without_disrupting_writer() {
    let temp = tempfile::tempdir().expect("tempdir");
    let agent_id = AgentId::parse("agent-active").expect("agent id");
    let mut store = AgentStore::open_fixture(temp.path()).expect("store");
    store
        .append_agent_event(agent_id.as_str(), None, started_event(&agent_id))
        .expect("creation");

    let snapshot = AgentJournalSnapshot::capture(temp.path(), [agent_id.clone()])
        .expect("active writer exposes committed checkpoint");
    let records = snapshot
        .records(&agent_id)
        .expect("selected journal")
        .collect::<Result<Vec<_>, _>>()
        .expect("valid checkpoint prefix");
    assert_eq!(records.len(), 1);

    store
        .append_agent_event(
            agent_id.as_str(),
            None,
            display_name_event(&agent_id, "still-live"),
        )
        .expect("later write survives trace");
}

/// An exact EOF match still needs a valid boundary witness before discovery
/// can report a fresh summary without replay.
#[test]
fn agent_checkpoint_listing_checks_exact_eof_boundary() {
    use std::time::Instant;

    use crate::agent_checkpoint::list_agent_entries_until_for_test;

    let temp = tempfile::tempdir().expect("tempdir");
    let id = AgentId::parse("checkpoint-boundary").expect("id");
    let mut store = AgentStore::open_fixture(temp.path()).expect("store");
    store
        .append_agent_event(id.as_str(), None, started_event(&id))
        .expect("creation");
    store
        .release_managed_agents(Duration::from_secs(2))
        .expect("release");
    let list = |deadline| {
        list_agent_entries_until_for_test(temp.path(), deadline)
            .expect("list")
            .remove(0)
    };
    let fresh = list(Instant::now());
    assert_eq!(fresh.status, crate::AgentListStatus::Fresh);
    let path = temp.path().join(id.as_str()).join("meta.json");
    let mut checkpoint = read_checkpoint(&path).expect("checkpoint");
    checkpoint.journal.boundary_blake3_128 = "0".repeat(32);
    checkpoint.summary.display_name = Some("stale".into());
    fs::write(&path, serde_json::to_vec(&checkpoint).expect("encode")).expect("replace");
    let stale = list(Instant::now());
    assert_ne!(stale.status, crate::AgentListStatus::Fresh);
    assert!(stale.summary.is_none());
    let rebuilt = list(Instant::now() + Duration::from_secs(60));
    assert_eq!(rebuilt.status, crate::AgentListStatus::Fresh);
    assert_eq!(rebuilt.summary, fresh.summary);
}

/// Inactive strict capture derives EOF without trusting a stale checkpoint
/// witness.
#[test]
fn journal_snapshot_uses_inactive_eof_despite_mismatched_checkpoint_boundary() {
    let temp = tempfile::tempdir().expect("tempdir");
    let agent_id = AgentId::parse("agent-active-boundary").expect("agent id");
    let mut store = AgentStore::open_fixture(temp.path()).expect("store");
    store
        .append_agent_event(agent_id.as_str(), None, started_event(&agent_id))
        .expect("creation");
    let checkpoint_path = temp.path().join(agent_id.as_str()).join("meta.json");
    let mut checkpoint = read_checkpoint(&checkpoint_path).expect("checkpoint");
    checkpoint.journal.boundary_blake3_128 = "0".repeat(32);
    fs::write(
        &checkpoint_path,
        serde_json::to_vec(&checkpoint).expect("encode checkpoint"),
    )
    .expect("rewrite checkpoint");

    drop(store);
    AgentJournalSnapshot::capture(temp.path(), [agent_id])
        .expect("inactive snapshot ignores stale checkpoint");
}

/// A live checkpoint with a mismatched replay cursor exhausts bounded
/// observation retries as checkpoint corruption while leaving its writer
/// usable.
#[test]
fn journal_snapshot_rejects_lock_held_checkpoint_sequence_mismatch() {
    let temp = tempfile::tempdir().expect("tempdir");
    let agent_id = AgentId::parse("agent-active-sequence").expect("agent id");
    let mut store = AgentStore::open_fixture(temp.path()).expect("store");
    store
        .append_agent_event(agent_id.as_str(), None, started_event(&agent_id))
        .expect("creation");
    let checkpoint_path = temp.path().join(agent_id.as_str()).join("meta.json");
    let mut checkpoint = read_checkpoint(&checkpoint_path).expect("checkpoint");
    checkpoint.journal.next_seq = checkpoint.journal.next_seq.next();
    fs::write(
        &checkpoint_path,
        serde_json::to_vec(&checkpoint).expect("encode checkpoint"),
    )
    .expect("rewrite checkpoint");

    let error = AgentJournalSnapshot::capture(temp.path(), [agent_id.clone()])
        .expect_err("live mismatched checkpoint cursor");
    assert!(matches!(
        error,
        AgentStoreError::Read { path, source }
            if path == checkpoint_path && source.kind() == io::ErrorKind::InvalidData
    ));
    store
        .append_agent_event(
            agent_id.as_str(),
            None,
            display_name_event(&agent_id, "still-live"),
        )
        .expect("writer survives failed trace");
}

/// Live capture reports a creation failure only after checking the complete
/// frame sequence and checkpoint cursor.
#[test]
fn journal_snapshot_live_checkpoint_errors_precede_invalid_creation() {
    use crate::agent_checkpoint::{journal_position, write_checkpoint_atomic};
    use crate::{AgentCheckpoint, AgentSummary};

    let temp = tempfile::tempdir().expect("tempdir");
    let agent_id = AgentId::parse("live-invalid-creation").expect("agent id");
    let agent_dir = temp.path().join(agent_id.as_str());
    fs::create_dir(&agent_dir).expect("agent directory");
    let lock = File::create(agent_dir.join("lock")).expect("writer lock");
    fs2::FileExt::lock_exclusive(&lock).expect("hold writer lock");
    let journal_path = agent_dir.join("events.cbor");
    let checkpoint_path = agent_dir.join("meta.json");
    let write_journal_and_checkpoint = |second_seq, next_seq| {
        let mut journal = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&journal_path)
            .expect("journal");
        for record in [
            history_record(0, display_name_event(&agent_id, "before creation")),
            history_record(second_seq, started_event(&agent_id)),
        ] {
            let mut payload = Vec::new();
            ciborium::into_writer(&record, &mut payload).expect("encode record");
            journal
                .write_all(&(payload.len() as u64).to_le_bytes())
                .expect("frame length");
            journal.write_all(&payload).expect("frame payload");
        }
        let checkpoint = AgentCheckpoint::new(
            agent_id.clone(),
            AgentSummary::default(),
            PersistedAgentEventSeq::new(next_seq),
            &journal_position(&mut journal).expect("bind journal"),
        );
        write_checkpoint_atomic(&checkpoint_path, &checkpoint).expect("publish checkpoint");
    };
    let capture = || AgentJournalSnapshot::capture(temp.path(), [agent_id.clone()]);

    write_journal_and_checkpoint(1, 2);
    assert!(matches!(
        capture(),
        Err(AgentStoreError::InvalidEvent { .. })
    ));
    let missing = AgentId::parse("missing-after-live").expect("agent id");
    assert!(matches!(
        AgentJournalSnapshot::capture(temp.path(), [agent_id.clone(), missing.clone()]),
        Err(AgentStoreError::JournalMissing { path })
            if path == temp.path().join(missing.as_str()).join("lock")
    ));

    write_journal_and_checkpoint(1, 3);
    assert!(matches!(
        capture(),
        Err(AgentStoreError::Read { path, source })
            if path == checkpoint_path && source.kind() == io::ErrorKind::InvalidData
    ));

    write_journal_and_checkpoint(2, 3);
    assert!(matches!(
        capture(),
        Err(AgentStoreError::InvalidSequence { path, .. }) if path == journal_path
    ));
}

/// Checkpoint production and validation share one fallible platform file
/// identity, so a writer can immediately read its own bound checkpoint.
#[test]
fn checkpoint_writer_reader_file_identity_round_trip() {
    let temp = tempfile::tempdir().expect("tempdir");
    let agent_id = AgentId::parse("agent-identity-round-trip").expect("agent id");
    let mut store = AgentStore::open_fixture(temp.path()).expect("store");
    store
        .append_agent_event(agent_id.as_str(), None, started_event(&agent_id))
        .expect("creation");
    let agent_dir = temp.path().join(agent_id.as_str());
    let mut journal = File::open(agent_dir.join("events.cbor")).expect("journal");

    let checkpoint =
        read_journal_bound_checkpoint(&agent_dir.join("meta.json"), &agent_id, &mut journal)
            .expect("writer checkpoint binds to its journal");

    assert_eq!(checkpoint.agent_id, agent_id);
    assert_eq!(
        checkpoint.journal.covered_bytes,
        journal.metadata().expect("journal metadata").len()
    );
}

/// Live capture retries an inconsistent atomic checkpoint observation and
/// accepts the next exact journal-bound replacement within its fixed attempt
/// budget.
#[test]
fn journal_snapshot_retries_live_checkpoint_atomic_replacement_race() {
    let temp = tempfile::tempdir().expect("tempdir");
    let agent_id = AgentId::parse("agent-checkpoint-race").expect("agent id");
    let target_root = temp.path().join("target");
    let agent_dir = target_root.join(agent_id.as_str());
    fs::create_dir_all(&agent_dir).expect("target agent dir");
    fs::File::create(agent_dir.join("lock")).expect("target lock");
    let generation_zero = prepared_snapshot_generation(temp.path(), &agent_id, 0);
    let generation_one = prepared_snapshot_generation(temp.path(), &agent_id, 1);
    install_snapshot_generation(&generation_zero, &agent_dir);
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(agent_dir.join("lock"))
        .expect("target lock");
    fs2::FileExt::lock_exclusive(&lock).expect("hold live writer lock");
    let checkpoint_path = agent_dir.join("meta.json");
    let expected = read_checkpoint(&generation_one.join("meta.json"))
        .expect("replacement checkpoint")
        .journal
        .covered_bytes;
    let attempts = Cell::new(0);
    let mut replacement = Some(generation_one);

    let covered =
        super::snapshot::capture_live_journal_for_test(&agent_dir, &agent_id, |attempt| {
            attempts.set(attempts.get() + 1);
            if attempt == 0 {
                install_snapshot_generation(
                    &replacement.take().expect("one replacement generation"),
                    &agent_dir,
                );
            }
        })
        .expect("second bounded observation succeeds");

    assert_eq!(attempts.get(), 2);
    assert_eq!(covered, expected);
    assert_eq!(
        read_checkpoint(&checkpoint_path)
            .expect("selected replacement checkpoint")
            .journal
            .covered_bytes,
        expected
    );
    fs2::FileExt::unlock(&lock).expect("release simulated writer");
    drop(lock);
    let mut store = AgentStore::open_fixture(&target_root).expect("reopen replacement generation");
    store
        .append_agent_event(
            agent_id.as_str(),
            None,
            display_name_event(&agent_id, "post-capture"),
        )
        .expect("replacement generation remains appendable");
}

fn prepared_snapshot_generation(root: &Path, agent_id: &AgentId, suffix_events: usize) -> PathBuf {
    let generation_root = root.join(format!("generation-{suffix_events}"));
    let mut store = AgentStore::open_fixture(&generation_root).expect("generation store");
    store
        .append_agent_event(agent_id.as_str(), None, started_event(agent_id))
        .expect("generation creation");
    for index in 0..suffix_events {
        store
            .append_agent_event(
                agent_id.as_str(),
                None,
                display_name_event(agent_id, &format!("generation-{suffix_events}-{index}")),
            )
            .expect("generation suffix");
    }
    drop(store);
    generation_root.join(agent_id.as_str())
}

fn prepared_collision_generation(root: &Path, agent_id: &AgentId, marker: &str) -> (PathBuf, u64) {
    let generation_root = root.join(format!("collision-{marker}"));
    let mut store = AgentStore::open_fixture(&generation_root).expect("generation store");
    store
        .append_agent_event(agent_id.as_str(), None, started_event(agent_id))
        .expect("generation creation");
    store
        .append_agent_event(
            agent_id.as_str(),
            None,
            display_name_event(agent_id, marker),
        )
        .expect("different equal-length prefix");
    let agent_dir = generation_root.join(agent_id.as_str());
    let final_record_offset = read_checkpoint(&agent_dir.join("meta.json"))
        .expect("middle checkpoint")
        .journal
        .covered_bytes;
    store
        .append_agent_event(
            agent_id.as_str(),
            None,
            display_name_event(agent_id, &"same-terminal-boundary-".repeat(8)),
        )
        .expect("identical long boundary suffix");
    drop(store);
    (agent_dir, final_record_offset)
}

fn install_snapshot_generation(source: &Path, target: &Path) {
    let checkpoint = read_checkpoint(&source.join("meta.json")).expect("source checkpoint");
    fs::rename(source.join("events.cbor"), target.join("events.cbor"))
        .expect("atomically replace journal generation");
    crate::agent_checkpoint::write_checkpoint_atomic(&target.join("meta.json"), &checkpoint)
        .expect("atomically publish bound checkpoint");
}

/// Equal-length generations with equal replay cursors and boundary witnesses
/// still cannot cross the open/checkpoint observation boundary.
#[test]
fn journal_snapshot_rejects_collision_shaped_generation_crossing() {
    let temp = tempfile::tempdir().expect("tempdir");
    let agent_id = AgentId::parse("agent-checkpoint-collision").expect("agent id");
    let target_root = temp.path().join("target");
    let agent_dir = target_root.join(agent_id.as_str());
    fs::create_dir_all(&agent_dir).expect("target agent dir");
    fs::File::create(agent_dir.join("lock")).expect("target lock");
    let (generation_zero, zero_final_offset) =
        prepared_collision_generation(temp.path(), &agent_id, "generation-a");
    let (generation_one, one_final_offset) =
        prepared_collision_generation(temp.path(), &agent_id, "generation-b");
    assert_eq!(zero_final_offset, one_final_offset);
    let checkpoint_zero =
        read_checkpoint(&generation_zero.join("meta.json")).expect("old checkpoint");
    let mut checkpoint_one =
        read_checkpoint(&generation_one.join("meta.json")).expect("new checkpoint");
    let old_bytes = fs::read(generation_zero.join("events.cbor")).expect("old journal");
    let mut new_bytes = fs::read(generation_one.join("events.cbor")).expect("new journal");
    new_bytes[usize::try_from(one_final_offset).expect("bounded offset")..]
        .copy_from_slice(&old_bytes[usize::try_from(zero_final_offset).expect("bounded offset")..]);
    fs::write(generation_one.join("events.cbor"), &new_bytes).expect("copy identical final record");
    checkpoint_one.journal.boundary_blake3_128 =
        checkpoint_zero.journal.boundary_blake3_128.clone();
    crate::agent_checkpoint::write_checkpoint_atomic(
        &generation_one.join("meta.json"),
        &checkpoint_one,
    )
    .expect("publish collision-shaped checkpoint");
    assert_eq!(
        checkpoint_zero.journal.covered_bytes,
        checkpoint_one.journal.covered_bytes
    );
    assert_eq!(
        checkpoint_zero.journal.next_seq,
        checkpoint_one.journal.next_seq
    );
    assert_eq!(
        checkpoint_zero.journal.boundary_blake3_128,
        checkpoint_one.journal.boundary_blake3_128
    );
    assert_ne!(old_bytes, new_bytes);
    install_snapshot_generation(&generation_zero, &agent_dir);
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(agent_dir.join("lock"))
        .expect("target lock");
    fs2::FileExt::lock_exclusive(&lock).expect("hold live writer lock");
    let attempts = Cell::new(0);
    let mut replacement = Some(generation_one);

    let covered =
        super::snapshot::capture_live_journal_for_test(&agent_dir, &agent_id, |attempt| {
            attempts.set(attempts.get() + 1);
            if attempt == 0 {
                install_snapshot_generation(
                    &replacement.take().expect("one replacement generation"),
                    &agent_dir,
                );
            }
        })
        .expect("identity mismatch retries to the exact replacement");

    assert_eq!(attempts.get(), 2);
    assert_eq!(covered, checkpoint_one.journal.covered_bytes);
    fs2::FileExt::unlock(&lock).expect("release simulated writer");
    drop(lock);
    let mut store = AgentStore::open_fixture(&target_root).expect("reopen replacement generation");
    store
        .append_agent_event(
            agent_id.as_str(),
            None,
            display_name_event(&agent_id, "post-collision-capture"),
        )
        .expect("replacement generation remains appendable");
}

/// Live capture attempts three real journal/checkpoint generation crossings
/// before returning a checkpoint-path error.
#[test]
fn journal_snapshot_live_checkpoint_retry_budget_is_bounded() {
    let temp = tempfile::tempdir().expect("tempdir");
    let agent_id = AgentId::parse("agent-checkpoint-budget").expect("agent id");
    let target_root = temp.path().join("target");
    let agent_dir = target_root.join(agent_id.as_str());
    fs::create_dir_all(&agent_dir).expect("target agent dir");
    fs::File::create(agent_dir.join("lock")).expect("target lock");
    install_snapshot_generation(
        &prepared_snapshot_generation(temp.path(), &agent_id, 0),
        &agent_dir,
    );
    let mut replacements = (1..=3)
        .map(|suffix| prepared_snapshot_generation(temp.path(), &agent_id, suffix))
        .collect::<VecDeque<_>>();
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(agent_dir.join("lock"))
        .expect("target lock");
    fs2::FileExt::lock_exclusive(&lock).expect("hold live writer lock");
    let checkpoint_path = agent_dir.join("meta.json");
    let attempts = Cell::new(0);

    let error = super::snapshot::capture_live_journal_for_test(&agent_dir, &agent_id, |_| {
        attempts.set(attempts.get() + 1);
        install_snapshot_generation(
            &replacements.pop_front().expect("replacement per attempt"),
            &agent_dir,
        );
    })
    .expect_err("retry budget exhausts");

    assert_eq!(attempts.get(), 3);
    assert!(matches!(
        error,
        AgentStoreError::Read { path, source }
            if path == checkpoint_path && source.kind() == io::ErrorKind::InvalidData
    ));
    fs2::FileExt::unlock(&lock).expect("release simulated writer");
    drop(lock);
    let mut store = AgentStore::open_fixture(&target_root).expect("reopen final generation");
    store
        .append_agent_event(
            agent_id.as_str(),
            None,
            display_name_event(&agent_id, "post-exhaustion"),
        )
        .expect("final replacement remains appendable");
}

/// A repair that exits without publishing a checkpoint must not strand a
/// snapshot on its live path or let it reuse the previously opened generation.
#[test]
fn journal_snapshot_rechecks_lock_after_missing_checkpoint() {
    let temp = tempfile::tempdir().expect("tempdir");
    let id = AgentId::parse("repair").expect("id");
    let dir = prepared_snapshot_generation(temp.path(), &id, 0);
    let root = dir.parent().expect("root");
    let replacement = prepared_snapshot_generation(temp.path(), &id, 1);
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(dir.join("lock"))
        .expect("lock");
    fs2::FileExt::lock_exclusive(&lock).expect("repair");
    fs::remove_file(dir.join("meta.json")).expect("no checkpoint");
    assert!(
        matches!(AgentJournalSnapshot::capture(root, [id.clone()]), Err(AgentStoreError::Read { source, .. }) if source.kind() == io::ErrorKind::NotFound)
    );

    let snapshot = AgentJournalSnapshot::capture_with_hooks(
        root,
        [id.clone()],
        u64::MAX,
        |_| {},
        |attempt| {
            assert_eq!(attempt, 0);
            fs::rename(replacement.join("events.cbor"), dir.join("events.cbor"))
                .expect("replace journal");
            fs2::FileExt::unlock(&lock).expect("repair exits");
        },
    )
    .expect("retry captures inactive journal");
    let records = snapshot
        .records(&id)
        .expect("journal")
        .collect::<Result<Vec<_>, _>>()
        .expect("valid records");
    assert_eq!(records.len(), 2);
    assert_eq!(
        fs2::FileExt::try_lock_exclusive(&lock)
            .expect_err("snapshot holds shared lock")
            .kind(),
        io::ErrorKind::WouldBlock
    );
    drop(snapshot);
    fs2::FileExt::try_lock_exclusive(&lock).expect("snapshot released");
}

/// Inactive capture must acquire the shared lock before selecting EOF, so
/// an append and writer release immediately before acquisition are included.
#[test]
fn journal_snapshot_selects_inactive_eof_after_lock_acquisition() {
    let temp = tempfile::tempdir().expect("tempdir");
    let agent_id = AgentId::parse("agent-race").expect("agent id");
    let mut store = AgentStore::open_fixture(temp.path()).expect("store");
    store
        .append_agent_event(agent_id.as_str(), None, started_event(&agent_id))
        .expect("creation");
    let journal_path = temp.path().join(agent_id.as_str()).join("events.cbor");
    let before_append = fs::metadata(&journal_path).expect("journal metadata").len();
    let mut store = Some(store);

    let snapshot = AgentJournalSnapshot::capture_for_test(temp.path(), [agent_id.clone()], |_| {
        store
            .as_mut()
            .expect("writer")
            .append_agent_event(
                agent_id.as_str(),
                None,
                display_name_event(&agent_id, "before-lock"),
            )
            .expect("append before snapshot lock");
        drop(store.take());
    })
    .expect("inactive snapshot after writer release");

    assert!(
        before_append
            < fs::metadata(&journal_path)
                .expect("updated journal metadata")
                .len()
    );
    assert_eq!(
        snapshot
            .records(&agent_id)
            .expect("snapshot records")
            .collect::<Result<Vec<_>, _>>()
            .expect("complete locked EOF")
            .len(),
        2
    );
}

/// Snapshot validation must reject a journal whose stored sequence no longer
/// matches its authoritative file position.
#[test]
fn journal_snapshot_rejects_non_monotonic_journal() {
    let temp = tempfile::tempdir().expect("tempdir");
    let agent_id = AgentId::parse("agent-corrupt").expect("agent id");
    {
        let mut store = AgentStore::open_fixture(temp.path()).expect("store");
        store
            .append_agent_event(agent_id.as_str(), None, started_event(&agent_id))
            .expect("creation");
    }
    let path = temp.path().join(agent_id.as_str()).join("events.cbor");
    let mut bytes = fs::read(&path).expect("journal");
    let seq = bytes
        .windows(5)
        .position(|window| window == b"\x63seq\x00")
        .map(|offset| offset + 4)
        .expect("sequence encoding");
    bytes[seq] = 1;
    fs::write(&path, bytes).expect("corrupt sequence");

    let error = AgentJournalSnapshot::capture(temp.path(), [agent_id])
        .expect_err("corrupt journal must fail");

    assert!(matches!(error, AgentStoreError::InvalidSequence { .. }));
}

/// Snapshot validation must reject a crash-torn frame rather than exporting a
/// valid prefix as though it were the complete journal.
#[test]
fn journal_snapshot_rejects_torn_journal() {
    let temp = tempfile::tempdir().expect("tempdir");
    let agent_id = AgentId::parse("agent-torn").expect("agent id");
    {
        let mut store = AgentStore::open_fixture(temp.path()).expect("store");
        store
            .append_agent_event(agent_id.as_str(), None, started_event(&agent_id))
            .expect("creation");
    }
    let path = temp.path().join(agent_id.as_str()).join("events.cbor");
    OpenOptions::new()
        .append(true)
        .open(&path)
        .expect("journal")
        .write_all(&[1, 2, 3])
        .expect("torn header");

    let error =
        AgentJournalSnapshot::capture(temp.path(), [agent_id]).expect_err("torn journal must fail");

    assert!(matches!(error, AgentStoreError::Read { .. }));
}

/// The live bound applies before frame decoding: damage before the bounded
/// checkpoint fingerprint cannot cause a decode error (or replay allocation).
#[test]
fn trace_export_oversized_live_prefix_rejects_before_decode() {
    use std::os::unix::fs::FileExt as _;
    let temp = tempfile::tempdir().expect("state");
    let id = AgentId::parse("active").expect("id");
    let agent_dir = prepared_snapshot_generation(temp.path(), &id, 1);
    let lock = fs::File::open(agent_dir.join("lock")).expect("open writer lock");
    fs2::FileExt::lock_exclusive(&lock).expect("hold writer lock");
    fs::OpenOptions::new()
        .write(true)
        .open(agent_dir.join("events.cbor"))
        .expect("journal")
        .write_all_at(&[255; 8], 0)
        .expect("damage first frame length");
    let result =
        AgentJournalSnapshot::capture_bounded(agent_dir.parent().expect("agents dir"), id, 1);
    assert!(
        matches!(result, Err(AgentStoreError::Read {source,..}) if source.to_string().contains("replay budget"))
    );
}

/// Cold classification is the complete strict predicate, not a directory,
/// first-frame, or unauthenticated history check.
#[test]
fn identity_probe_matches_strict_history_with_independent_limits() {
    let temp = tempfile::tempdir().expect("root");
    let id = AgentId::parse("cold").expect("id");
    let owner = Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("owner"));
    owner.bind_agent_load_policy(|root| root == Path::new("/allowed"));
    let store = AgentStore::open_managed(temp.path(), owner).expect("store");
    let probe = store.agent_identity_probe(&id);
    let dir = temp.path().join(id.as_str());
    let path = dir.join("events.cbor");
    let check = |expected| {
        assert_eq!(store.local_agent_identity(&id), None);
        assert_eq!(store.agent_has_committed_identity(&id), expected);
        assert_eq!(
            store
                .agent_identity_probe(&id)
                .resolve()
                .expect("completed")
                .is_some(),
            expected
        );
    };
    check(false);
    fs::create_dir_all(&dir).expect("directory");
    fs::write(dir.join("meta.json"), "{}").expect("metadata");
    check(false);
    fs::write(&path, []).expect("empty");
    check(false);
    let frame = |record: &PersistedAgentEvent| {
        let mut payload = Vec::new();
        ciborium::into_writer(record, &mut payload).expect("encode");
        let mut bytes = (payload.len() as u64).to_le_bytes().to_vec();
        bytes.extend(payload);
        bytes
    };
    let mut start = history_record(0, started_event(&id));
    fs::write(&path, frame(&start)).expect("unstamped");
    check(false);
    start.trace_origin = Some(crate::AgentTraceOrigin {
        session_id: "s1".parse().expect("session"),
        project_root: b"/allowed".to_vec(),
    });
    let first = frame(&start);
    let mut suffix = history_record(1, display_name_event(&id, "next"));
    suffix.trace_origin = start.trace_origin.clone();
    let valid = [first.clone(), frame(&suffix)].concat();
    fs::write(&path, &valid).expect("valid");
    check(true);
    let bytes = valid.len() as u64 - 16;
    assert_eq!(
        probe
            .resolve_with_budget(ProbeBudget { bytes, records: 2 })
            .expect("exact"),
        Some(start.observation_id)
    );
    for budget in [
        ProbeBudget {
            bytes: bytes - 1,
            records: 2,
        },
        ProbeBudget { bytes, records: 1 },
    ] {
        assert!(matches!(
            probe.resolve_with_budget(budget),
            Err(AgentStoreError::IdentityProbeLimit)
        ));
    }
    let provenance = dir.join("journal-wire-protocol");
    fs::write(&provenance, "bad provenance").expect("sidecar");
    check(false);
    fs::write(
        &provenance,
        format!(
            "tau-journal-wire {}\n{}",
            tau_proto::PROTOCOL_VERSION,
            "x".repeat(4096)
        ),
    )
    .expect("oversized sidecar");
    check(false);
    fs::remove_file(provenance).expect("remove sidecar");
    suffix.trace_origin.as_mut().expect("origin").project_root = b"/denied".to_vec();
    for bad in [
        frame(&suffix),
        first.clone(),
        vec![0; 3],
        vec![1, 0, 0, 0, 0, 0, 0, 0, 255],
    ] {
        fs::write(&path, [first.clone(), bad].concat()).expect("invalid suffix");
        check(false);
    }
    // Over-budget header without a payload must fail *before* read_exact.
    fs::write(
        &path,
        [first, MAX_RECORD_BYTES.to_le_bytes().to_vec()].concat(),
    )
    .expect("header");
    assert!(matches!(
        probe.resolve(),
        Err(AgentStoreError::IdentityProbeLimit)
    ));
}

/// A completely full cold prefix used to make even the first repair append
/// permanently impossible. Genuine pressure must still reject without mutation,
/// then release the same small append across eviction and a second restart.
#[test]
fn managed_history_full_cold_prefix_allows_small_suffix_under_pressure() {
    let temp = tempfile::tempdir().expect("tempdir");
    let id = AgentId::parse("full-prefix").expect("agent");
    let append = |store: &mut AgentStore, seq: u64| {
        store.append_agent_event(
            id.as_str(),
            None,
            display_name_event(&id, &format!("name-{seq}")),
        )
    };
    {
        let seed = Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("seed owner"));
        let mut fixture = AgentStore::open_managed(temp.path(), seed.clone()).expect("seed store");
        fixture.reserve_new_agent(id.as_str()).expect("reserve");
        fixture
            .append_agent_event(id.as_str(), None, started_event(&id))
            .expect("create");
        for seq in 1..1024 {
            append(&mut fixture, seq).expect("seed record");
        }
        seed.release(
            &fixture.managed_persistence_leases(),
            Duration::from_secs(2),
        )
        .expect("release generation");
    }
    let owner = Arc::new(
        SemanticPersistenceOwner::new(crate::PersistenceCapacity {
            max_bytes: 2 * 1024 * 1024,
            max_frames: 1,
            ..Default::default()
        })
        .expect("bounded owner"),
    );
    let mut store = AgentStore::open_managed(temp.path(), owner.clone()).expect("managed store");
    store.prepare_existing_agent(id.as_str()).expect("recover");
    let durable = || {
        assert_eq!(
            owner.wait_for_latest_durability_for_test(Duration::from_secs(2)),
            crate::DurabilityBarrierOutcome::Durable
        )
    };
    for seq in 1024..1090 {
        append(&mut store, seq).expect("append suffix");
        durable();
    }
    let complete = store.agent_events(id.as_str()).expect("complete snapshot");
    assert_eq!(complete.len(), 1090);
    assert!(
        store
            .resident_agent_records(&id)
            .expect("resident")
            .iter()
            .eq(&complete)
    );
    let pin = (managed_agent_encoded_event_bytes(&complete[1055..]), 35);
    assert_eq!(store.agent_history_pin_usage(&id, 1055).expect("pin"), pin);
    let held = store.persistence_leases[&id]
        .try_reserve_frame()
        .expect("hold only slot");
    store
        .evict_agent_history(&id, Some(1055))
        .expect("evict prefix");
    assert_eq!(
        store
            .agent_history_pin_usage(&id, 1055)
            .expect("preserved pin"),
        pin
    );
    assert!(matches!(
        append(&mut store, 1090),
        Err(AgentStoreError::Persistence(
            PersistenceAdmissionError::Full
        ))
    ));
    assert_eq!(store.loaded_agent_record_count(&id), Some(1090));
    assert_eq!(
        store.agent(id.as_str()).expect("agent").display_name(),
        Some("name-1089")
    );
    drop(held);
    append(&mut store, 1090).expect("retry");
    owner
        .release(&store.managed_persistence_leases(), Duration::from_secs(2))
        .expect("release");
    drop(store);
    let cold = AgentStore::open(temp.path()).expect("cold store");
    let replay = cold.agent_events(id.as_str()).expect("replay");
    assert_eq!(&replay[..1090], &complete);
    assert_eq!(replay.len(), 1091);
    assert_eq!(
        cold.agent(id.as_str()).expect("cold agent").display_name(),
        Some("name-1090")
    );
}
