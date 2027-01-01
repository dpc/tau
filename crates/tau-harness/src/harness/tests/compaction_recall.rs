//! Recall crosses real canonical compaction, worker, and prompt ownership
//! paths.

use super::*;
use crate::agent::ActivationDispatchState;
use crate::blob_worker::BlobWorker;
use crate::event::HarnessCommand;

/// Starts reactive compaction through its normal provider terminal path.
pub(super) fn compact(h: &mut Harness) -> (AgentId, AgentPromptCreated) {
    enable_recall_fixture(h);
    h.submit_user_prompt(
        "s1".parse().expect("session"),
        "lost recall detail".to_owned(),
    )
    .expect("initial inference");
    compact_after_overflow(h)
}

fn enable_recall_fixture(h: &mut Harness) {
    h.prompt_coordination
        .prompt_runtime
        .recall_eager_test_delivery = false;
    dispatch::enable_remote_compaction_for_test_model(h);
    h.provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("test model")
        .supports_standalone_compaction = true;
}

fn compact_after_overflow(h: &mut Harness) -> (AgentId, AgentPromptCreated) {
    let original = read_nth_prompt_created(h, 0);
    let cid = h
        .runtime_agent_id_for_target_agent(Some(original.agent_id.as_str()))
        .expect("runtime owner");
    h.handle_provider_response_finished(dispatch::context_overflow_response(&original))
        .expect("reactive overflow");
    let compact = read_nth_prompt_created(h, 1);
    assert_eq!(
        compact.operation,
        tau_proto::PromptOperation::StandaloneCompaction
    );
    h.handle_provider_response_finished(dispatch::standalone_compaction_success_response(
        &compact,
        "accepted summary",
    ))
    .expect("compaction terminal");
    (cid, compact)
}

/// Receives a physical archive result while retaining its charged permit.
pub(super) fn completion(h: &mut Harness) -> Box<crate::compaction_recall::RecallCompleted> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(Instant::now() < deadline, "recall completion missing");
        if let Ok(HarnessEvent::Command(command)) =
            h.runtime_io.rx.recv_timeout(Duration::from_millis(20))
        {
            match command {
                HarnessCommand::RecallCompleted(done) => return done,
                other => h.handle_harness_command(other).expect("runtime command"),
            }
        }
    }
}

/// The next provider request waits for a full archive, contains one framed
/// locator, and keeps replacement bytes unchanged. Repeated callbacks cannot
/// send a second request or redo paid compaction.
#[test]
fn recall_precedes_resumed_inference_and_completion_is_exactly_once() {
    let td = TempDir::new().expect("state");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let (cid, compact_prompt) = compact(&mut h);
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(event, Event::AgentPromptCreated(_)))
            .count(),
        2
    );
    assert!(h.send_prompt_to_agent_for(&cid).is_none());
    let done = completion(&mut h);
    let descriptor = done.result.clone().expect("archive");
    // Even a matching interceptor on a current peer cannot park inference
    // behind this passive observation. Older prefix observers cannot decode it.
    let ready_name = tau_proto::EventName::AGENT_COMPACTION_ARCHIVE_READY;
    let interceptor = connect_test_tool(&mut h, "archive-interceptor");
    let current = crate::test_connection_id("archive-interceptor");
    h.runtime_io
        .bus
        .set_protocol_version(&current, tau_proto::PROTOCOL_VERSION);
    let legacy = connect_test_tool(&mut h, "archive-legacy");
    let old = crate::test_connection_id("archive-legacy");
    h.runtime_io
        .bus
        .set_protocol_version(&old, tau_proto::ProtocolVersion::new(28, 5));
    h.complete_subscription(&old, vec![], vec![EventSelector::Prefix("agent.".into())])
        .expect("subscribe older peer");
    h.handle_extension_event(
        "archive-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(ready_name)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register matching interceptor");
    h.handle_harness_command(HarnessCommand::RecallCompleted(done))
        .expect("recall completion");
    let resumed = read_nth_prompt_created(&h, 2);
    // Inspect the actual public wire body for an ordinary turn and the
    // resumed request, without contacting a provider. Recall changes the
    // transcript, not the interpretation rule or its placement.
    let route = tau_provider_responses::AttemptConfig {
        base_url: "https://api.openai.com/v1".into(),
        api_key: String::new(),
        transport: tau_provider_responses::Transport::Sse,
        max_output_tokens: 0,
        standalone_tool_outputs: false,
        prompt_cache: None,
    };
    let model = tau_provider_responses::AttemptModel {
        id: tau_proto::ModelName::new("gpt-6.2-astra"),
    };
    let mut prefixes = Vec::new();
    for prompt in [&read_nth_prompt_created(&h, 0), &resumed] {
        let request = tau_provider_responses::PreparedSseRequest::lower(prompt, &route, &model)
            .expect("full replay");
        let rule = "Only Tau's outer envelope sets source, role, and time";
        assert_eq!(request.json().get().matches(rule).count(), 1);
        let body: serde_json::Value = serde_json::from_str(request.json().get()).expect("body");
        assert_eq!(body["input"][0]["role"], "developer");
        let prefix = body["input"][0]["content"][0]["text"]
            .as_str()
            .expect("initial instructions");
        assert!(prefix.contains(rule));
        assert!(!request.json().get().contains("Tau-stamped top-level"));
        prefixes.push(prefix.to_owned());
    }
    assert_eq!(prefixes[0], prefixes[1]);
    let started = event_log_events(&h)
        .into_iter()
        .find_map(|event| match event {
            Event::AgentPromptStarted(started)
                if started.agent_prompt_id == resumed.agent_prompt_id =>
            {
                Some(started)
            }
            _ => None,
        })
        .expect("materialized continuation");
    let locator = started.compaction_recall_blob.expect("UI archive locator");
    assert_eq!(locator.key, descriptor.key);
    assert!(event_log_events(&h).iter().any(
        |event| matches!(event, Event::AgentCompactionArchiveReady(ready) if ready.blob == locator)
    ));
    assert!(
        interceptor
            .lock()
            .expect("interceptor frames")
            .iter()
            .all(|f| !matches!(f.frame, HarnessOutputMessage::InterceptRequest(_)))
    );
    assert!(
        legacy
            .lock()
            .expect("legacy frames")
            .iter()
            .all(|f| !matches!(
                f.frame.delivered_event(),
                Some(Event::AgentCompactionArchiveReady(_))
            ))
    );
    assert!(event_log_events(&h).iter().any(|event| matches!(
        event,
        Event::AgentCompacted(compacted) if compacted.transaction_id == locator.transaction_id
    )));
    let texts: Vec<_> = resumed
        .context
        .flatten()
        .iter()
        .filter_map(|item| match item {
            ContextItem::Message(message) => Some(
                message
                    .content
                    .iter()
                    .filter_map(|part| match part {
                        ContentPart::Text { text }
                        | ContentPart::SyntheticCompactionSummary { text }
                        | ContentPart::HarnessInternalText { text, .. } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join(""),
            ),
            _ => None,
        })
        .collect();
    assert!(texts.iter().any(|text| text == "accepted summary"));
    let notice = texts
        .iter()
        .find(|text| text.contains(&descriptor.key.to_string()))
        .expect("recall notice");
    assert!(
        tau_proto::SemanticEnvelope::CompactionRecall
            .family()
            .matches_whole(notice)
    );
    assert!(notice.starts_with("<pre_compaction_transcript time="));
    assert!(notice.contains("events.jsonl"));
    assert!(notice.contains("tau-self-knowledge-pre-compaction-record"));
    assert_eq!(notice.matches("<tau-blob:").count(), 1);
    assert!(h.send_prompt_to_agent_for(&cid).is_none());
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(event, Event::AgentPromptCreated(_)))
            .count(),
        3
    );
    assert_eq!(event_log_events(&h).iter().filter(|event| matches!(event, Event::AgentCompacted(event) if event.compact_prompt_id == compact_prompt.agent_prompt_id)).count(), 1);
}

/// Complete a manual compaction without a follow-up inference, then force
/// the archive-ready observation alone to encounter admission pressure.
fn idle_locator_full(h: &mut Harness) -> (AgentId, tau_proto::AgentCompactionArchiveReady) {
    h.prompt_coordination
        .prompt_runtime
        .recall_eager_test_delivery = false;
    dispatch::enable_remote_compaction_for_test_model(h);
    h.provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("model")
        .supports_standalone_compaction = true;
    let session = "s1".parse::<tau_proto::SessionId>().expect("session");
    h.submit_user_prompt(session.clone(), "detail".to_owned())
        .expect("inference");
    let initial = read_nth_prompt_created(h, 0);
    let agent_id = initial.agent_id;
    let cid = h
        .runtime_agent_id_for_target_agent(Some(agent_id.as_str()))
        .expect("runtime owner");
    h.handle_provider_response_finished(dispatch::provider_text_response(
        &initial.agent_prompt_id,
        agent_id.clone(),
        "done",
    ))
    .expect("finish");
    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        session,
        Some(agent_id.as_str()),
    );
    let compact = read_nth_prompt_created(h, 1);
    h.handle_provider_response_finished(dispatch::standalone_compaction_success_response(
        &compact, "summary",
    ))
    .expect("manual compaction");
    let done = completion(h);
    let key = done.result.as_ref().expect("archive").key.clone();
    let transaction_id = event_log_events(h)
        .into_iter()
        .find_map(|event| match event {
            Event::AgentCompacted(c) => Some(c.transaction_id),
            _ => None,
        })
        .expect("committed boundary");
    reject_next_semantic_admission(h);
    h.handle_harness_command(HarnessCommand::RecallCompleted(done))
        .expect("archive completion");
    assert!(
        !event_log_events(h)
            .iter()
            .any(|e| matches!(e, Event::AgentCompactionArchiveReady(_)))
    );
    (
        cid,
        tau_proto::AgentCompactionArchiveReady {
            agent_id,
            blob: tau_proto::CompactionRecallBlob {
                transaction_id,
                key,
            },
        },
    )
}

/// A capacity edge alone restores the idle compact row, including for late
/// subscribers, without dispatching another prompt.
#[test]
fn idle_archive_locator_retries_only_until_admission() {
    let td = TempDir::new().expect("state");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let observe = |h: &mut Harness, name: &str| {
        let sink = connect_test_tool(h, name);
        let id = crate::test_connection_id(name);
        h.runtime_io
            .bus
            .set_protocol_version(&id, tau_proto::PROTOCOL_VERSION);
        let selectors = vec![EventSelector::Exact(
            tau_proto::EventName::AGENT_COMPACTION_ARCHIVE_READY,
        )];
        h.complete_subscription(&id, selectors.clone(), selectors)
            .expect("subscribe");
        drive_harness_until_history_complete(h);
        sink
    };
    let live = observe(&mut h, "live");
    let (_, ready) = idle_locator_full(&mut h);
    reject_next_semantic_admission(&h);
    h.handle_publication_capacity_ready();
    assert!(
        !event_log_events(&h)
            .iter()
            .any(|e| matches!(e, Event::AgentCompactionArchiveReady(_)))
    );
    h.session_runtime
        .persistence_owner
        .as_ref()
        .expect("owner")
        .signal_capacity_ready_for_test();
    h.observe_semantic_persistence_progress();
    assert_eq!(
        dispatch::event_log_count(
            &h,
            |e| matches!(e, Event::AgentCompactionArchiveReady(r) if r == &ready)
        ),
        1
    );
    h.handle_publication_capacity_ready();
    assert_eq!(
        dispatch::event_log_count(&h, |e| matches!(e, Event::AgentCompactionArchiveReady(_))),
        1
    );
    assert_eq!(
        dispatch::event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        2
    );
    let late = observe(&mut h, "late");
    for (sink, replay) in [(live, false), (late, true)] {
        let deliveries = sink
            .lock()
            .expect("frames")
            .iter()
            .filter_map(|f| f.frame.as_delivery())
            .filter(|d| matches!(d.event(), Event::AgentCompactionArchiveReady(r) if r == &ready))
            .map(|d| d.replay)
            .collect::<Vec<_>>();
        assert_eq!(deliveries, [replay]);
    }
}

/// Neither retirement nor a non-Full rejection leaves a live retry owner.
#[test]
fn idle_archive_locator_drops_on_retirement_or_closed_journal() {
    for retire in [true, false] {
        let td = TempDir::new().expect("state");
        let mut h = quiet_provider_harness(td.path()).expect("harness");
        let (cid, ready) = idle_locator_full(&mut h);
        let pending = |h: &Harness| {
            h.prompt_coordination
                .prompt_runtime
                .recall
                .values()
                .any(|s| s.pending_locator.is_some())
        };
        assert!(pending(&h));
        if retire {
            h.retire_agent_recall(&cid);
        } else {
            let lease = h
                .session_runtime
                .agent_store
                .managed_persistence_lease(&ready.agent_id)
                .expect("lease");
            h.session_runtime
                .persistence_owner
                .as_ref()
                .expect("owner")
                .release(&[lease], Duration::from_secs(5))
                .expect("release journal");
        }
        h.handle_publication_capacity_ready();
        assert!(!pending(&h));
        assert!(
            !event_log_events(&h)
                .iter()
                .any(|e| matches!(e, Event::AgentCompactionArchiveReady(_)))
        );
    }
}

/// Finish reactive recovery, then discard the runtime archive cache as on
/// reload. The next ordinary checkpoint must rebuild from the compacted tree.
pub(super) fn compact_to_idle(h: &mut Harness) -> (AgentId, tau_proto::AgentId) {
    let (cid, compact) = compact(h);
    let done = completion(h);
    h.handle_harness_command(HarnessCommand::RecallCompleted(done))
        .expect("ready");
    let resumed = read_nth_prompt_created(h, 2);
    h.handle_provider_response_finished(dispatch::provider_text_response(
        &resumed.agent_prompt_id,
        resumed.agent_id,
        "done",
    ))
    .expect("finish recovery");
    h.retire_agent_recall(&cid);
    (cid, compact.agent_id)
}

/// A UI cancellation without a provider id settles the exact checkpoint.
/// Only the independent committed archive may still report readiness.
#[test]
fn recall_ui_cancel_settles_parked_inference_before_late_completion() {
    for ordinary in [true, false] {
        let td = TempDir::new().expect("state");
        let mut h = quiet_provider_harness(td.path()).expect("harness");
        let (cid, agent_id) = if ordinary {
            let ids = compact_to_idle(&mut h);
            h.submit_user_prompt("s1".parse().expect("session"), "fresh inference".to_owned())
                .expect("dispatch");
            ids
        } else {
            let (cid, compact) = compact(&mut h);
            (cid, compact.agent_id)
        };
        let done = completion(&mut h);
        let key = done.result.as_ref().expect("archive").key.clone();
        let id = h.parked_recall_prompt_id(&cid).expect("parked").clone();
        assert_eq!(
            matches!(
                h.agent_runtime.agent_registry.agents[&cid].turn.turn_state,
                AgentTurnState::Idle
            ),
            ordinary
        );
        let client = crate::harness::harness_connection_id();
        let mut request = tau_proto::UiCancelPrompt {
            session_id: "s1".parse().expect("session"),
            target_agent_id: Some(agent_id.clone()),
            agent_prompt_id: Some(read_nth_prompt_created(&h, 0).agent_prompt_id),
        };
        h.handle_cancel_prompt(client, &request);
        assert_eq!(h.parked_recall_prompt_id(&cid), Some(&id));
        connect_test_tool(&mut h, "cancel-interceptor");
        h.handle_extension_event(
            "cancel-interceptor",
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(
                    tau_proto::EventName::AGENT_PROMPT_TERMINATED,
                )],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("intercept terminal");
        let before = event_log_events(&h).len();
        request.agent_prompt_id = None;
        h.handle_cancel_prompt(client, &request);
        assert!(h.runtime_io.publication.pending_intercept.is_some());
        h.handle_publication_capacity_ready();
        h.handle_extension_event(
            "cancel-interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(None),
            })),
        )
        .expect("pass cancellation");
        assert!(h.runtime_io.publication.pending_intercept.is_none());
        let agent = &h.agent_runtime.agent_registry.agents[&cid];
        assert!(matches!(agent.turn.turn_state, AgentTurnState::Idle));
        assert!(
            matches!(
                agent.dispatch.activation_dispatch,
                ActivationDispatchState::None
            ),
            "ordinary={ordinary} dispatch={:?}",
            agent.dispatch.activation_dispatch
        );
        assert!(agent.dispatch.in_flight_prompt.is_none());
        assert!(agent.dispatch.pending_cancel.is_none());
        h.handle_harness_command(HarnessCommand::RecallCompleted(done))
            .expect("late ready");
        let events = event_log_events(&h);
        let canceled = |e: &Event| matches!(e, Event::AgentPromptTerminated(t) if t.agent_prompt_id == id && t.reason == tau_proto::AgentPromptTerminationReason::Canceled);
        assert_eq!(events.iter().filter(|e| canceled(e)).count(), 1);
        assert_eq!(events[before..].iter().filter(|e| matches!(e, Event::AgentCompactionArchiveReady(ready) if ready.blob.key == key)).count(), usize::from(!ordinary));
        assert!(
            !events[before..]
                .iter()
                .any(|e| matches!(e, Event::AgentPromptCreated(_) | Event::UiCancelPrompt(_)))
        );
        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(agent_id.as_str())
            .expect("journal");
        assert_eq!(records.iter().filter(|r| canceled(&r.event)).count(), 1);
        let index = records
            .iter()
            .position(|r| canceled(&r.event))
            .expect("cancel");
        let mut cut = tau_core::AgentTree::try_from_events(agent_id.clone(), &records[..index])
            .expect("pre-cancel cut");
        let terminal = &records[index];
        if ordinary {
            // The earlier compacted successor reached prompt start. Even
            // before its provider response, local pre-start authority is gone.
            let started_id = read_nth_prompt_created(&h, 2).agent_prompt_id;
            let start = records.iter().position(|r| matches!(&r.event, Event::AgentPromptStarted(p) if p.agent_prompt_id == started_id)).expect("started");
            let mut started_cut =
                tau_core::AgentTree::try_from_events(agent_id.clone(), &records[..=start])
                    .expect("started cut");
            let mut late = terminal.clone();
            late.seq = started_cut.next_event_seq();
            late.parent = tau_core::AgentEventParent::from_head(
                started_cut
                    .unresolved_inference_through(&started_id)
                    .expect("successor"),
            );
            let Event::AgentPromptTerminated(t) = &mut late.event else {
                unreachable!()
            };
            t.agent_prompt_id = started_id;
            assert!(started_cut.apply_persisted_record(&late).is_err());
        } else {
            let initial = read_nth_prompt_created(&h, 0);
            let outer = tau_proto::AgentOuterTurnId::for_prompt(&initial.agent_prompt_id);
            assert_eq!(records[index+1..].iter().filter(|r| matches!(&r.event, Event::AgentOuterTurnFinished(f) if f.outer_turn_id == outer)).count(), 1);
            let mut decision = terminal.clone();
            let Event::AgentPromptTerminated(t) = &mut decision.event else {
                unreachable!()
            };
            t.automatic_compaction_decision = Some(tau_proto::AutomaticCompactionDecision {
                transaction_id: tau_proto::CompactionTransactionId::parse("ct-probe").expect("id"),
                outer_turn_id: outer,
                model: initial.model,
                threshold: tau_proto::TokenCount::new(100),
                evidence: None,
            });
            assert!(cut.apply_persisted_record(&decision).is_err());
            let mut wrong = terminal.clone();
            wrong.parent = tau_core::AgentEventParent::Root;
            assert!(cut.apply_persisted_record(&wrong).is_err());
            let mut stale = terminal.clone();
            let Event::AgentPromptTerminated(t) = &mut stale.event else {
                unreachable!()
            };
            t.reason = tau_proto::AgentPromptTerminationReason::Stale;
            assert!(cut.apply_persisted_record(&stale).is_err());
        }
        cut.apply_persisted_record(terminal)
            .expect("cancel before outer finish");
        assert!(matches!(
            cut.inference_dispatch_recovery(),
            Some(tau_core::InferenceDispatchRecovery::CompletedThrough(_))
        ));
        assert!(cut.standalone_compaction_recovery().is_none());
        assert!(cut.pending_interrupted_inference().is_none());
        let mut duplicate = terminal.clone();
        duplicate.seq = cut.next_event_seq();
        assert!(cut.apply_persisted_record(&duplicate).is_err());

        // Crash before the actual return to idle. The old runtime can leave
        // an unmatched turn, but cancellation must suppress recovery work.
        h.shutdown().expect("shutdown");
        drop(h);
        dispatch::interrupted_inference::install_agent_crash_cut(
            td.path(),
            agent_id.as_str(),
            &records[..=index],
        );
        let mut restored = quiet_provider_harness_with_start_reason(
            td.path(),
            tau_proto::SessionStartReason::Resume,
        )
        .expect("restore");
        assert!(
            !event_log_events(&restored)
                .iter()
                .any(|e| matches!(e, Event::AgentPromptCreated(_)))
        );
        let replayed = restored
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(agent_id.as_str())
            .expect("reopened cut");
        assert!(!replayed[index + 1..].iter().any(|r| matches!(
            r.event,
            Event::AgentPromptTerminated(_) | Event::AgentOuterTurnFinished(_)
        )));
        let restored_cid = restored
            .runtime_agent_id_for_target_agent(Some(agent_id.as_str()))
            .expect("loaded");
        assert!(matches!(
            restored.agent_runtime.agent_registry.agents[&restored_cid]
                .dispatch
                .activation_dispatch,
            ActivationDispatchState::None
        ));
        restored
            .submit_user_prompt("s1".parse().expect("session"), "next".to_owned())
            .expect("next dispatch");
        assert_ne!(read_nth_prompt_created(&restored, 0).agent_prompt_id, id);
    }
}

/// Cancellation/retirement after physical publication cannot revive the stale
/// checkpoint or consume a new runtime owner's callback.
#[test]
fn recall_late_completion_after_owner_retirement_cannot_dispatch() {
    let td = TempDir::new().expect("state");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let (cid, _) = compact(&mut h);
    let done = completion(&mut h);
    assert!(done.result.is_ok());
    h.cancel_agent_synchronized_publications(&cid);
    h.handle_harness_command(HarnessCommand::RecallCompleted(done))
        .expect("late completion");
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(event, Event::AgentPromptCreated(_)))
            .count(),
        2
    );
}

/// Session-owned storage is off, but the durable agent still publishes and
/// receives the transcript locator for its standalone compaction.
#[test]
fn recall_ephemeral_session_archives_durable_agent_transcript() {
    let td = TempDir::new().expect("state");
    let mut h = quiet_provider_harness_ephemeral(td.path()).expect("ephemeral harness");
    compact(&mut h);
    let done = completion(&mut h);
    let key = done.result.as_ref().expect("archive").key.clone();
    h.handle_harness_command(HarnessCommand::RecallCompleted(done))
        .expect("recall completion");
    let resumed = read_nth_prompt_created(&h, 2);
    assert!(resumed.context.flatten().iter().any(|item| matches!(item,
        ContextItem::Message(message) if message.content.iter().any(|part| matches!(part,
            ContentPart::Text { text } if text.starts_with("<pre_compaction_transcript ")
                && text.contains(&tau_proto::blob_reference(&key))
        ))
    )));
    assert!(event_log_events(&h).iter().any(|event| matches!(
        event, Event::AgentCompactionArchiveReady(ready) if ready.blob.key == key
    )));
}

fn assert_recall_omitted(h: &Harness, td: &TempDir) {
    let resumed = read_nth_prompt_created(h, 2);
    assert!(resumed.context.flatten().iter().any(|item| matches!(item,
        ContextItem::Message(message) if message.content.iter().any(|part| matches!(part,
            ContentPart::Text { text } | ContentPart::SyntheticCompactionSummary { text }
                if text == "accepted summary"
        ))
    )));
    assert!(!resumed.context.flatten().iter().any(|item| matches!(item,
        ContextItem::Message(message) if message.content.iter().any(|part| matches!(part,
            ContentPart::Text { text } if text.contains("<pre_compaction_transcript")
        ))
    )));
    let events = event_log_events(h);
    assert!(events.iter().any(|event| matches!(
        event, Event::AgentPromptStarted(started)
            if started.agent_prompt_id == resumed.agent_prompt_id
                && started.compaction_recall_blob.is_none()
    )));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::AgentCompactionArchiveReady(_)))
    );
    assert!(h.prompt_coordination.prompt_runtime.recall.is_empty());
    assert!(h.runtime_io.blobs.is_none());
    assert!(!td.path().join("blobs").exists());
}

/// Memory-only harnesses resume with the accepted replacement and no recall.
#[test]
fn recall_memory_only_harness_omits_transcript_notice() {
    let td = TempDir::new().expect("state");
    let mut h = quiet_provider_harness_with_start_reason_and_storage_mode(
        td.path(),
        tau_proto::SessionStartReason::Initial,
        crate::HarnessStorageMode::MemoryOnly,
    )
    .expect("memory-only harness");
    compact(&mut h);
    assert_recall_omitted(&h, &td);
}

/// Creating an ephemeral agent explicitly or inheriting the policy from a
/// parent must not write an archive in an otherwise durable harness.
#[test]
fn recall_ephemeral_agents_and_children_omit_transcript_notice() {
    for inherited in [false, true] {
        let td = TempDir::new().expect("state");
        let mut h = quiet_provider_harness(td.path()).expect("harness");
        enable_recall_fixture(&mut h);
        let mut create = |request_id: &str, ephemeral, parent_agent, prompt: Option<&str>| {
            h.handle_ui_create_agent_from(
                &crate::test_connection_id("ui-create-test"),
                tau_proto::UiCreateAgent {
                    response_schema: None,
                    request_id: request_id.to_owned(),
                    literal: false,
                    session_id: "s1".parse().expect("session"),
                    role: "engineer".to_owned(),
                    model_override: None,
                    effort_override: None,
                    metadata: Vec::new(),
                    initial_prompt: prompt.map(str::to_owned),
                    message_class: tau_proto::PromptMessageClass::User,
                    originator: tau_proto::PromptOriginator::User,
                    ctx_id: prompt.map(|_| request_id.to_owned()),
                    parent_agent,
                    ephemeral,
                },
            )
            .expect("create agent");
            event_log_events(&h)
                .into_iter()
                .rev()
                .find_map(|event| match event {
                    Event::AgentStarted(started) => Some(started.agent_id),
                    _ => None,
                })
                .expect("created agent")
        };
        let detail = "lost recall detail";
        let parent = create("parent", true, None, (!inherited).then_some(detail));
        let owner = if inherited {
            create("child", false, Some(parent), Some(detail))
        } else {
            parent
        };
        assert_eq!(read_nth_prompt_created(&h, 0).agent_id, owner);
        compact_after_overflow(&mut h);
        assert_recall_omitted(&h, &td);
    }
}

/// A crash-equivalent cut after successful compaction/CAS publication but
/// before callback delivery rebuilds the same archive from journals, even if
/// shared objects are missing, without another standalone provider request.
#[test]
fn recall_restart_rebuilds_missing_object_without_repeating_compaction() {
    let td = TempDir::new().expect("state");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let (_, compact_prompt) = compact(&mut h);
    let done = completion(&mut h);
    let original_key = done.result.as_ref().expect("initial archive").key.clone();
    h.shutdown().expect("shutdown");
    drop(done);
    drop(h);
    wait_for_session_unlock(td.path(), "s1");
    std::fs::remove_dir_all(td.path().join("blobs")).expect("simulate missing objects");
    let restored =
        quiet_provider_harness_with_start_reason(td.path(), tau_proto::SessionStartReason::Resume)
            .expect("cold restore");
    let resumed = read_nth_prompt_created(&restored, 0);
    assert_eq!(resumed.operation, tau_proto::PromptOperation::Inference);
    assert!(event_log_events(&restored).iter().any(|event| matches!(
        event,
        Event::AgentPromptStarted(started)
            if started.compaction_recall_blob.as_ref().is_some_and(|blob| blob.key == original_key)
    )));
    assert!(resumed.context.flatten().iter().any(|item| matches!(item,
        ContextItem::Message(message) if message.content.iter().any(|part| matches!(part,
            ContentPart::Text { text } if text.contains(&original_key.to_string())
        ))
    )));
    let records = restored
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(compact_prompt.agent_id.as_str())
        .expect("restored journal");
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(record.event, Event::AgentStandaloneCompactionStarted(_)))
            .count(),
        1
    );
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(record.event, Event::AgentCompacted(_)))
            .count(),
        1
    );
}

/// Recall uses the same finite worker admission as ordinary transfers. Busy
/// cannot stall inference indefinitely or turn an accepted summary into retry.
#[test]
fn recall_busy_preserves_summary_and_resumes_with_unavailable_notice() {
    let td = TempDir::new().expect("state");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let mut worker = BlobWorker::start(td.path(), h.runtime_io.tx.clone()).expect("worker");
    for index in 0..8 {
        worker
            .submit(
                "test".to_owned(),
                crate::test_connection_id("test"),
                tau_proto::BlobRequest {
                    request_id: format!("busy-{index}").parse().expect("request"),
                    expected_session_id: "s1".parse().expect("session"),
                    op: tau_proto::BlobOp::Available,
                },
            )
            .expect("occupy physical permit");
    }
    h.runtime_io.blobs = Some(worker);
    compact(&mut h);
    assert_eq!(
        h.session_runtime
            .persistence_owner
            .as_ref()
            .expect("owner")
            .wait_for_latest_durability_for_test(Duration::from_secs(5)),
        tau_core::DurabilityBarrierOutcome::Durable,
    );
    // Observe the writer frontier without consuming the eight queued blob
    // completions: their physical permits must still make recall Busy.
    h.observe_semantic_persistence_progress();
    let resumed = read_nth_prompt_created(&h, 2);
    assert!(resumed.context.flatten().iter().any(|item| matches!(item,
        ContextItem::Message(message) if message.content.iter().any(|part| matches!(part,
            ContentPart::Text { text } if text.contains("recall is unavailable")
        ))
    )));
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(event, Event::AgentCompacted(_)))
            .count(),
        1
    );
}

/// Owns a deterministic writer pause; a failed assertion must still unblock
/// teardown instead of stranding the persistence worker.
struct PausedWriter(Arc<tau_core::SemanticPersistenceOwner>);

impl Drop for PausedWriter {
    fn drop(&mut self) {
        self.0.pause_frame_writes_for_test(false);
    }
}

/// Pauses frame writes only after the source agent's physical generation
/// exists.
fn pause_writer(h: &mut Harness) -> PausedWriter {
    ensure_test_user_agent(h);
    let owner = h
        .session_runtime
        .persistence_owner
        .as_ref()
        .expect("persistent owner")
        .clone();
    assert_eq!(
        owner.wait_for_latest_durability_for_test(Duration::from_secs(5)),
        tau_core::DurabilityBarrierOutcome::Durable
    );
    owner.pause_frame_writes_for_test(true);
    PausedWriter(owner)
}

/// An accepted but unwritten compaction parks metadata only: no blob
/// worker or deletion guard is occupied. The real frontier wake admits exactly
/// one job, whose completion releases exactly one provider request.
#[test]
fn recall_frontier_wakeup_admits_only_after_accepted_prefix_is_written() {
    let td = TempDir::new().expect("state");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let pause = pause_writer(&mut h);
    let (cid, _) = compact(&mut h);
    assert!(
        h.runtime_io.blobs.is_none(),
        "no physical permit before readable frontier"
    );
    h.observe_semantic_persistence_progress();
    assert!(
        h.runtime_io.blobs.is_none(),
        "unrelated progress cannot fabricate frontier"
    );
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(event, Event::AgentPromptCreated(_)))
            .count(),
        2
    );
    let owner = pause.0.clone();
    drop(pause);
    assert_eq!(
        owner.wait_for_latest_durability_for_test(Duration::from_secs(5)),
        tau_core::DurabilityBarrierOutcome::Durable
    );
    let done = completion(&mut h);
    assert!(done.result.is_ok());
    h.handle_harness_command(HarnessCommand::RecallCompleted(done))
        .expect("completion");
    assert_eq!(
        read_nth_prompt_created(&h, 2).operation,
        tau_proto::PromptOperation::Inference
    );
    h.observe_semantic_persistence_progress();
    assert!(h.send_prompt_to_agent_for(&cid).is_none());
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(event, Event::AgentPromptCreated(_)))
            .count(),
        3
    );
}

/// Frontier and worker waits share one nonrenewable runtime deadline. Expiry
/// releases inference even before physical completion; late work cannot revive
/// or overwrite that outcome.
#[test]
fn recall_deadline_releases_frontier_and_worker_waits_without_retry() {
    for awaiting_frontier in [true, false] {
        let td = TempDir::new().expect("state");
        let mut h = quiet_provider_harness(td.path()).expect("harness");
        let pause = awaiting_frontier.then(|| pause_writer(&mut h));
        compact(&mut h);
        let done = (!awaiting_frontier).then(|| completion(&mut h));
        let deadline = h
            .next_compaction_recall_deadline()
            .expect("pending recall deadline");
        h.process_runtime_deadlines_at(deadline);
        assert!(h.next_compaction_recall_deadline().is_none());
        let resumed = read_nth_prompt_created(&h, 2);
        assert!(resumed.context.flatten().iter().any(|item| matches!(item,
            ContextItem::Message(message) if message.content.iter().any(|part| matches!(part,
                ContentPart::Text { text } if text.contains("recall is unavailable")
            ))
        )));
        drop(pause);
        if let Some(done) = done {
            h.handle_harness_command(HarnessCommand::RecallCompleted(done))
                .expect("late completion");
        } else {
            h.observe_semantic_persistence_progress();
            assert!(h.runtime_io.blobs.is_none());
        }
        assert_eq!(
            event_log_events(&h)
                .iter()
                .filter(|event| matches!(event, Event::AgentPromptCreated(_)))
                .count(),
            3
        );
    }
}

/// A live wait retains P1 while later human and message activations queue.
#[test]
fn recall_live_activation_keeps_ordinary_checkpoint_until_delivery() {
    for peer in [false, true] {
        let td = TempDir::new().expect("state");
        let mut h = quiet_provider_harness(td.path()).expect("harness");
        let (cid, agent) = compact_to_idle(&mut h);
        h.submit_user_prompt("s1".parse().expect("session"), "first".to_owned())
            .expect("dispatch");
        let done = completion(&mut h);
        let key = done.result.as_ref().expect("archive").key.clone();
        let id = h.parked_recall_prompt_id(&cid).expect("parked").clone();
        assert!(!h.uncertain_supersession_is_eligible(&cid, &id));
        if peer {
            let agent_id = agent.clone();
            h.publish_event(
                Some(crate::harness::harness_connection_id()),
                Event::AgentMessageReceived(tau_proto::AgentMessageReceived {
                    delivery_delay: None,
                    peer_address: None,
                    intended_recipient: None,
                    route_request: None,
                    peer_review: None,
                    message_id: tau_proto::AgentMessageId::parse("queued-wake")
                        .expect("test identifier must satisfy its grammar"),
                    sender_id: crate::parse_agent_id("manager"),
                    sender_session_id: None,
                    cli_origin: None,
                    recipient_id: crate::parse_agent_id(&agent_id),
                    kind: tau_proto::AgentMessageKind::Message,
                    watch_provider_status: None,
                    watch_work_status: None,
                    watch_long_wait: None,
                    watch_lifecycle: None,
                    sender_notice: None,
                    recipient_notice: None,
                    message: "queued wake".to_owned().into(),
                }),
            );
        } else {
            h.handle_authenticated_ui_prompt_submitted(
                crate::harness::harness_connection_id(),
                tau_proto::UiPromptSubmitted {
                    response_schema: None,
                    delivery_delay: None,
                    literal: true,
                    session_id: h.session_runtime.current_session_id.clone(),
                    text: "second input while recall waits".to_owned(),
                    agent_id: agent.clone(),
                    message_class: tau_proto::PromptMessageClass::User,
                    originator: tau_proto::PromptOriginator::User,
                    ctx_id: None,
                },
            )
            .expect("queue without superseding live checkpoint");
        }
        assert!(!h.uncertain_supersession_is_eligible(&cid, &id));
        assert!(
            !h.prompt_coordination
                .prompt_runtime
                .pending_uncertain_supersessions
                .contains_key(&cid)
        );
        h.handle_harness_command(HarnessCommand::RecallCompleted(done))
            .expect("ready");
        let sent = read_nth_prompt_created(&h, 3);
        assert_eq!(sent.agent_prompt_id, id);
        let context = serde_json::to_string(&sent.context).expect("context");
        assert!(context.contains(&key.to_string()));
        let queued = if peer {
            "queued wake"
        } else {
            "second input while recall waits"
        };
        assert!(!context.contains(queued));
        h.handle_provider_response_finished(dispatch::provider_text_response(&id, agent, "done"))
            .expect("finish first");
        let next = read_nth_prompt_created(&h, 4);
        assert!(
            serde_json::to_string(&next.context)
                .expect("context")
                .contains(queued)
        );
        let events = event_log_events(&h);
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, Event::AgentPromptCreated(p) if p.agent_prompt_id == id))
                .count(),
            1
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, Event::AgentPromptTerminated(t) if t.agent_prompt_id == id))
        );
    }
}
