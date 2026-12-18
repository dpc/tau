//! Directed acceptance, concurrency, replay and asynchronous persistence
//! oracles.

use std::num::NonZeroU64;

use tau_proto::{MessageAcceptanceOutcome as Outcome, MessageAcceptanceRequest};

use super::dispatch::event_log_count;
use super::*;

mod pending;
mod routing;

/// Manual activation consumes an accepted pull-only external fact without
/// inventing an empty UI context item or reaccepting the fact.
#[test]
fn empty_submit_flushes_pull_only_external_message() {
    let td = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let target = durable_agent_id_for_conversation(&h, &cid);
    bridge(&mut h);
    let mut input = request(&h, &target, "manual-flush");
    input.report.delivery_delay = Some(Duration::MAX);
    submit(&mut h, input);
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        0
    );
    h.flush_pending_input(&cid);
    h.flush_pending_input(&cid);
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        1
    );
    assert_eq!(canonical_count(&h), 1);
    assert!(
        serde_json::to_string(&read_nth_prompt_created(&h, 0))
            .expect("prompt")
            .contains("immutable incoming body")
    );
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_message_wakes
            .is_empty()
    );
}

/// Connect one authenticated publisher and retain its directed reply sink.
fn bridge(h: &mut Harness) -> Arc<Mutex<Vec<RoutedFrame>>> {
    let frames =
        connect_ready_configured_extension(h, "accept-bridge", "gccp", tau_proto::ClientKind::Tool);
    h.extensions
        .entries
        .get_mut("accept-bridge")
        .expect("bridge")
        .peer_capabilities = [tau_proto::PeerCapability::MessageBridge]
        .into_iter()
        .collect();
    frames
}

/// Build a stable semantic message; only the attempt correlation changes.
fn request(h: &Harness, target: &AgentId, attempt: &str) -> MessageAcceptanceRequest {
    MessageAcceptanceRequest {
        request_id: attempt.to_owned(),
        session_id: h.session_runtime.current_session_id.clone(),
        mode: tau_proto::MessageAcceptanceMode::AcceptNew,
        report: tau_proto::MessageDelivered::new(
            tau_proto::RawMessagePublisherId::new("untrusted-claim"),
            tau_proto::MessageAgentTarget::new(target.as_str()),
            tau_proto::MessageFactId::new("stable-message"),
            tau_proto::MessageParty {
                stable_id: "peer-address".to_owned(),
                display_name: None,
                sender_auth: None,
                sender_trust: Some(tau_proto::MessageSenderTrust::Untrusted),
            },
            None,
            "immutable incoming body",
        ),
    }
}

/// Exercise the configured-extension protocol ingress, not the private handler.
fn submit(h: &mut Harness, request: MessageAcceptanceRequest) {
    h.handle_extension_message(
        &crate::test_connection_id("accept-bridge"),
        HarnessInputMessage::MessageAcceptanceRequest(Box::new(request)),
    )
    .expect("directed acceptance ingress");
}

/// Enter through the actual decoded-frame path with a controlled receipt cut.
fn submit_at(h: &mut Harness, message: HarnessInputMessage, received_at: Instant) {
    let frame_bytes = tau_proto::ProtocolMessageBytes::new(
        tau_proto::encode_message_to_vec(&message)
            .expect("frame")
            .len() as u64,
    )
    .expect("nonempty frame");
    h.handle_runtime_event(
        HarnessEvent::FromConnection {
            connection_id: crate::test_connection_id("accept-bridge"),
            message: Box::new(message),
            frame_bytes,
            decoded_at: received_at,
        },
        &mut 0,
    )
    .expect("receipt ingress");
}

/// Accepted retries may change advice but cannot reset the first receipt or
/// turn one already-owned finite occurrence into passive input.
#[test]
fn source_delivery_acceptance_freezes_original_receipt() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let target = ensure_test_user_agent(&mut h);
    let frames = bridge(&mut h);
    let received_at = Instant::now() - Duration::from_secs(30);
    let mut input = request(&h, &target, "first");
    input.report.delivery_delay = Some(Duration::from_secs(60));
    submit_at(
        &mut h,
        HarnessInputMessage::MessageAcceptanceRequest(Box::new(input.clone())),
        received_at,
    );
    assert_eq!(
        outcome(&frames, "first"),
        Some(Outcome::Accepted { duplicate: false })
    );
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        0
    );
    let cid = h.agent_runtime.agent_registry.agent_routes[&target].clone();
    let deadline = |h: &Harness| {
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_message_wakes
            .front()
            .expect("pending wake")
            .delivery_schedule
            .as_ref()
            .expect("schedule")
            .deadline(DeliveryDeadlineKind::Idle)
    };
    assert_eq!(deadline(&h), Some(received_at + Duration::from_secs(60)));
    input.request_id = "duplicate".to_owned();
    input.report.delivery_delay = Some(Duration::MAX);
    submit(&mut h, input);
    assert_eq!(
        outcome(&frames, "duplicate"),
        Some(Outcome::Accepted { duplicate: true })
    );
    assert_eq!(canonical_count(&h), 1);
    assert_eq!(deadline(&h), Some(received_at + Duration::from_secs(60)));
}

/// A report's original frame receipt survives raw publication and held
/// canonical interception; an already-expired budget starts work as soon as it
/// is admitted.
#[test]
fn source_delivery_report_receipt_survives_canonical_interception() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let target = ensure_test_user_agent(&mut h);
    bridge(&mut h);
    connect_test_tool(&mut h, "accept-interceptor");
    h.handle_extension_event(
        "accept-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::MESSAGE_DELIVERED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept");
    let mut input = request(&h, &target, "report");
    input.report.publisher_extension_id = tau_proto::RawMessagePublisherId::new("gccp");
    input.report.delivery_delay = Some(Duration::from_secs(30));
    submit_at(
        &mut h,
        HarnessInputMessage::emit(Event::MessageDeliveredReported(input.report)),
        Instant::now() - Duration::from_secs(60),
    );
    assert_eq!(canonical_count(&h), 0);
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        0
    );
    h.handle_extension_event(
        "accept-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release canonical publication");
    assert_eq!(canonical_count(&h), 1);
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        1
    );
}

/// Pull-only facts and attached notices never wake alone, but a due input pulls
/// both passive and future-deadline context into the same provider request.
#[test]
fn source_delivery_due_input_coalesces_passive_and_future_context() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let target = ensure_test_user_agent(&mut h);
    bridge(&mut h);
    for (id, delay) in [
        ("passive-body", Duration::MAX),
        ("future-body", Duration::from_secs(3600)),
    ] {
        let mut input = request(&h, &target, id);
        input.report.message_id = tau_proto::MessageFactId::new(id);
        input.report.text = id.to_owned();
        input.report.delivery_delay = Some(delay);
        input.report.incoming_notice = Some(
            tau_proto::MessageIncomingNotice::new(
                "endpoint".to_owned(),
                "attached-guidance".to_owned(),
            )
            .expect("notice"),
        );
        submit(&mut h, input);
    }
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        0
    );
    assert_eq!(canonical_count(&h), 2);
    let mut trigger = request(&h, &target, "trigger");
    trigger.report.message_id = tau_proto::MessageFactId::new("trigger");
    trigger.report.text = "due-body".to_owned();
    trigger.report.delivery_delay = Some(Duration::ZERO);
    submit(&mut h, trigger);
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        1
    );
    let prompt = serde_json::to_string(&read_nth_prompt_created(&h, 0)).expect("prompt");
    for text in [
        "passive-body",
        "future-body",
        "due-body",
        "attached-guidance",
    ] {
        assert!(prompt.contains(text), "missing {text}");
    }
    assert!(prompt.find("attached-guidance") < prompt.find("passive-body"));
    assert!(h.derive_replay_message_wakes(target.as_str()).is_empty());
}

/// Cold restart cannot promote a surviving pull-only fact into a wake.
#[test]
fn source_delivery_pull_only_survives_cold_restart() {
    let tmp = TempDir::new().expect("tempdir");
    let target;
    {
        let mut h = quiet_provider_harness(tmp.path()).expect("harness");
        target = ensure_test_user_agent(&mut h);
        bridge(&mut h);
        let mut input = request(&h, &target, "passive");
        input.report.delivery_delay = Some(Duration::MAX);
        submit(&mut h, input);
        assert_eq!(
            event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
            0
        );
        h.shutdown().expect("flush");
    }
    let mut h =
        quiet_provider_harness_with_start_reason(tmp.path(), tau_proto::SessionStartReason::Resume)
            .expect("cold resume");
    h.process_notification_delivery_deadlines_at(Instant::now() + Duration::from_secs(86_400));
    h.try_advance_queue();
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        0
    );
    bridge(&mut h);
    let mut trigger = request(&h, &target, "trigger");
    trigger.report.message_id = tau_proto::MessageFactId::new("trigger");
    trigger.report.text = "post-restart-trigger".to_owned();
    trigger.report.delivery_delay = Some(Duration::ZERO);
    submit(&mut h, trigger);
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        1
    );
    let prompt = serde_json::to_string(&read_nth_prompt_created(&h, 0)).expect("prompt");
    assert!(prompt.contains("immutable incoming body"));
    assert!(prompt.contains("post-restart-trigger"));
}

/// Overflowing finite advice is a refusal, never an implicit pull-only fact.
#[test]
fn source_delivery_finite_overflow_is_rejected() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let target = ensure_test_user_agent(&mut h);
    let frames = bridge(&mut h);
    let mut input = request(&h, &target, "overflow");
    input.report.delivery_delay = Some(Duration::MAX - Duration::from_nanos(1));
    submit(&mut h, input);
    assert!(matches!(
        outcome(&frames, "overflow"),
        Some(Outcome::Rejected { .. })
    ));
    assert_eq!(canonical_count(&h), 0);
}

/// Extract one exact private attempt outcome without treating events as ACKs.
fn outcome(frames: &Arc<Mutex<Vec<RoutedFrame>>>, attempt: &str) -> Option<Outcome> {
    frames
        .lock()
        .expect("frames")
        .iter()
        .find_map(|frame| match &frame.frame {
            HarnessOutputMessage::MessageAcceptanceResult(result)
                if result.request_id == attempt =>
            {
                Some(result.outcome.clone())
            }
            _ => None,
        })
}

/// Count only canonical inputs, independently of wake dispatch timing.
fn canonical_count(h: &Harness) -> usize {
    event_log_events(h)
        .iter()
        .filter(|event| matches!(event, Event::MessageDelivered(_)))
        .count()
}

/// Reconnect hints never rewrite the first accepted display (even absence),
/// enqueue another canonical input, or weaken canonical sender/body matching.
/// Live provider context and journal replay retain the same frozen snapshot.
#[test]
fn connection_display_retries_preserve_first_accepted_snapshot() {
    for initial in [None, NonZeroU64::new(7)] {
        let tmp = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(tmp.path()).expect("harness");
        let target = ensure_test_user_agent(&mut h);
        let frames = bridge(&mut h);
        let mut input = request(&h, &target, "first");
        input.report.connection_id = initial;
        submit(&mut h, input.clone());
        assert_eq!(
            outcome(&frames, "first"),
            Some(Outcome::Accepted { duplicate: false })
        );
        for (attempt, mode, hint) in [
            (
                "reconnect",
                tau_proto::MessageAcceptanceMode::AcceptNew,
                NonZeroU64::new(8),
            ),
            (
                "existing",
                tau_proto::MessageAcceptanceMode::ExistingOnly,
                None,
            ),
        ] {
            input.request_id = attempt.to_owned();
            input.mode = mode;
            input.report.connection_id = hint;
            submit(&mut h, input.clone());
            assert_eq!(
                outcome(&frames, attempt),
                Some(Outcome::Accepted { duplicate: true })
            );
        }
        input.mode = tau_proto::MessageAcceptanceMode::AcceptNew;
        for field in ["sender", "body"] {
            let mut changed = input.clone();
            changed.request_id = field.to_owned();
            if field == "sender" {
                changed.report.sender.stable_id.push_str("-changed");
            } else {
                changed.report.text.push_str("-changed");
            }
            submit(&mut h, changed);
            assert!(matches!(
                outcome(&frames, field),
                Some(Outcome::Rejected { .. })
            ));
        }
        assert_eq!(canonical_count(&h), 1);
        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(target.as_str())
            .expect("records");
        let accepted = records
            .iter()
            .find_map(|record| match &record.event {
                Event::MessageDelivered(fact) => Some(fact),
                _ => None,
            })
            .expect("canonical message");
        assert_eq!(accepted.connection_id, initial);
        assert_eq!(accepted.sender.stable_id, "peer-address");
        let cold = tau_core::AgentTree::try_from_events(target.clone(), &records).expect("replay");
        let live = h
            .session_runtime
            .agent_store
            .load_agent(target.as_str())
            .expect("load")
            .expect("tree");
        let context = crate::prompt::assemble_prompt_context_from(live, live.head())
            .context
            .flatten();
        assert_eq!(
            context,
            crate::prompt::assemble_prompt_context_from(&cold, cold.head())
                .context
                .flatten()
        );
        let text = serde_json::to_string(&context).expect("context");
        assert_eq!(text.contains("connection_id=\\\"7\\\""), initial.is_some());
        assert_eq!(
            text.contains("sender_ref=\\\"peer-address\\\""),
            initial.is_none()
        );
        assert!(!text.contains("connection_id=\\\"8\\\""));
    }
}

/// Refused and duplicate-only attempts cannot consume guidance eligibility.
/// Maximum-sized bridge input keeps its immutable notice through canonical
/// stamping, content-conflict handling, live projection and cold
/// reconstruction.
#[test]
fn incoming_notice_acceptance_preserves_snapshot_without_consuming_refused_attempts() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let target = ensure_test_user_agent(&mut h);
    let frames = bridge(&mut h);
    let mut input = request(&h, &target, "refused");
    input.report.text = "b".repeat(65536);
    input.report.incoming_notice = Some(
        tau_proto::MessageIncomingNotice::new("endpoint".to_owned(), "refused-advice".to_owned())
            .expect("notice"),
    );
    reject_next_semantic_admission(&h);
    submit(&mut h, input.clone());
    assert!(matches!(
        outcome(&frames, "refused"),
        Some(Outcome::Rejected { .. })
    ));
    assert_eq!(canonical_count(&h), 0);

    let guidance = "g".repeat(65536);
    input.request_id = "accepted".to_owned();
    input.report.incoming_notice = Some(
        tau_proto::MessageIncomingNotice::new("endpoint".to_owned(), guidance.clone())
            .expect("notice"),
    );
    submit(&mut h, input.clone());
    assert_eq!(
        outcome(&frames, "accepted"),
        Some(Outcome::Accepted { duplicate: false })
    );
    input.request_id = "duplicate".to_owned();
    input.mode = tau_proto::MessageAcceptanceMode::ExistingOnly;
    submit(&mut h, input.clone());
    assert_eq!(
        outcome(&frames, "duplicate"),
        Some(Outcome::Accepted { duplicate: true })
    );
    input.request_id = "changed".to_owned();
    input.report.incoming_notice = Some(
        tau_proto::MessageIncomingNotice::new("endpoint".to_owned(), "changed-advice".to_owned())
            .expect("notice"),
    );
    submit(&mut h, input.clone());
    assert!(matches!(
        outcome(&frames, "changed"),
        Some(Outcome::Rejected { .. })
    ));
    assert_eq!(canonical_count(&h), 1);
    input.request_id = "new-message".to_owned();
    input.report.message_id = tau_proto::MessageFactId::new("new-message");
    input.mode = tau_proto::MessageAcceptanceMode::AcceptNew;
    submit(&mut h, input);
    assert_eq!(
        outcome(&frames, "new-message"),
        Some(Outcome::Accepted { duplicate: false })
    );

    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(target.as_str())
        .expect("records");
    let cold = tau_core::AgentTree::try_from_events(target.clone(), &records).expect("replay");
    let live = h
        .session_runtime
        .agent_store
        .load_agent(target.as_str())
        .expect("load")
        .expect("tree");
    let visible = crate::prompt::assemble_prompt_context_from(live, live.head())
        .context
        .flatten();
    assert_eq!(
        visible,
        crate::prompt::assemble_prompt_context_from(&cold, cold.head())
            .context
            .flatten()
    );
    let text = serde_json::to_string(&visible).expect("context");
    assert_eq!(text.matches(&guidance).count(), 1);
    assert!(!text.contains("refused-advice"));
    assert!(!text.contains("changed-advice"));
    assert!(!text.contains("untrusted-claim"));
    assert!(text.contains("gccp"));
}

/// Lost results, cache eviction and changed content must never produce another
/// canonical input or activation; ordinary emits retain their old semantics.
#[test]
fn message_acceptance_deduplicates_retained_input_and_preserves_ordinary_reports() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let target = ensure_test_user_agent(&mut h);
    let frames = bridge(&mut h);
    let first = request(&h, &target, "first");
    submit(&mut h, first.clone());
    assert_eq!(
        outcome(&frames, "first"),
        Some(Outcome::Accepted { duplicate: false })
    );
    let wakes = h.agent_runtime.agent_registry.agents[&target]
        .dispatch
        .pending_message_wakes
        .len();
    assert_eq!(canonical_count(&h), 1);
    assert!(
        !event_log_events(&h)
            .iter()
            .any(|event| matches!(event, Event::MessageDeliveredReported(_)))
    );
    frames.lock().expect("lost response").clear();
    h.session_runtime
        .agent_store
        .evict_agent_history(&target, None)
        .expect("evict history cache");
    let mut retry = first.clone();
    retry.request_id = "retry".to_owned();
    retry.mode = tau_proto::MessageAcceptanceMode::ExistingOnly;
    submit(&mut h, retry.clone());
    assert_eq!(
        outcome(&frames, "retry"),
        Some(Outcome::Accepted { duplicate: true })
    );
    assert_eq!(canonical_count(&h), 1);
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&target]
            .dispatch
            .pending_message_wakes
            .len(),
        wakes
    );
    retry.request_id = "conflict".to_owned();
    retry.report.text.push_str(" changed");
    submit(&mut h, retry);
    assert!(matches!(
        outcome(&frames, "conflict"),
        Some(Outcome::Rejected { .. })
    ));
    assert_eq!(canonical_count(&h), 1);

    // A forged marker on ordinary reports cannot opt into dedup.
    let mut report = first.report;
    report.publisher_extension_id = tau_proto::RawMessagePublisherId::new("gccp");
    report.idempotent_acceptance = true;
    for _ in 0..2 {
        h.handle_extension_event_inner(
            &crate::test_connection_id("accept-bridge"),
            Event::MessageDeliveredReported(report.clone()),
        )
        .expect("ordinary report");
    }
    assert_eq!(canonical_count(&h), 3);
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(target.as_str())
        .expect("history");
    let marked: Vec<_> = records
        .iter()
        .filter_map(|record| match &record.event {
            Event::MessageDelivered(message) if message.idempotent_acceptance => Some(message),
            _ => None,
        })
        .collect();
    assert_eq!(marked.len(), 1);
    assert_eq!(marked[0].publisher_extension_id.as_str(), "gccp");
}

/// A queued duplicate rechecks at commit, not before interception; immutable
/// canonical facts also retain their existing must-pass/drop protection.
#[test]
fn message_acceptance_serializes_overlapping_intercepted_attempts() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let target = ensure_test_user_agent(&mut h);
    let frames = bridge(&mut h);
    connect_test_tool(&mut h, "accept-interceptor");
    h.handle_extension_event(
        "accept-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::MESSAGE_DELIVERED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept");
    let first = request(&h, &target, "first");
    let mut second = first.clone();
    second.request_id = "second".to_owned();
    submit(&mut h, first);
    submit(&mut h, second);
    assert_eq!(outcome(&frames, "first"), None);
    assert_eq!(canonical_count(&h), 0);
    for _ in 0..2 {
        h.handle_extension_event(
            "accept-interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Drop,
            })),
        )
        .expect("must-pass canonical fact");
    }
    assert_eq!(
        outcome(&frames, "first"),
        Some(Outcome::Accepted { duplicate: false })
    );
    assert_eq!(
        outcome(&frames, "second"),
        Some(Outcome::Accepted { duplicate: true })
    );
    assert_eq!(canonical_count(&h), 1);
}

/// Queue rejection is a definite refusal; paused filesystem writes never delay
/// a later successful ordinary acceptance or its duplicate response.
#[test]
fn message_acceptance_respects_nonblocking_persistence_admission() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let target = ensure_test_user_agent(&mut h);
    let frames = bridge(&mut h);
    let mut input = request(&h, &target, "refused");
    reject_next_semantic_admission(&h);
    submit(&mut h, input.clone());
    assert!(matches!(
        outcome(&frames, "refused"),
        Some(Outcome::Rejected { .. })
    ));
    assert_eq!(canonical_count(&h), 0);
    let owner = h
        .session_runtime
        .persistence_owner
        .as_ref()
        .expect("owner")
        .clone();
    owner.pause_frame_writes_for_test(true);
    input.request_id = "paused".to_owned();
    submit(&mut h, input.clone());
    let accepted = outcome(&frames, "paused");
    input.request_id = "paused-retry".to_owned();
    submit(&mut h, input);
    let duplicate = outcome(&frames, "paused-retry");
    owner.pause_frame_writes_for_test(false);
    assert_eq!(accepted, Some(Outcome::Accepted { duplicate: false }));
    assert_eq!(duplicate, Some(Outcome::Accepted { duplicate: true }));
    assert_eq!(canonical_count(&h), 1);
}

/// Invalid input, unavailable targets and missing bridge authority cannot
/// become fallback journal facts or create recipient agents.
#[test]
fn message_acceptance_does_not_append_unprojectable_unloaded_or_unauthorized_input() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let target = ensure_test_user_agent(&mut h);
    let frames = bridge(&mut h);
    let mut input = request(&h, &target, "empty");
    input.report.text.clear();
    submit(&mut h, input);
    assert!(matches!(
        outcome(&frames, "empty"),
        Some(Outcome::Rejected { .. })
    ));
    let missing: AgentId = "missing".parse().expect("agent");
    let input = request(&h, &missing, "missing");
    submit(&mut h, input);
    assert!(matches!(
        outcome(&frames, "missing"),
        Some(Outcome::Unknown { .. })
    ));
    let input = request(&h, &target, "unauthorized");
    h.extensions
        .entries
        .get_mut("accept-bridge")
        .expect("bridge")
        .peer_capabilities
        .clear();
    submit(&mut h, input);
    assert!(matches!(
        outcome(&frames, "unauthorized"),
        Some(Outcome::Rejected { .. })
    ));
    assert_eq!(canonical_count(&h), 0);
    assert!(!h.agent_runtime.agent_registry.agents.contains_key(&missing));
}

/// Interception cannot preserve authority across a session generation change.
#[test]
fn message_acceptance_rechecks_session_generation_after_interception() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let target = ensure_test_user_agent(&mut h);
    let frames = bridge(&mut h);
    connect_test_tool(&mut h, "accept-interceptor");
    h.handle_extension_event(
        "accept-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::MESSAGE_DELIVERED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept");
    let input = request(&h, &target, "stale");
    submit(&mut h, input);
    h.session_runtime.current_session_generation = h
        .session_runtime
        .current_session_generation
        .saturating_next();
    h.handle_extension_event(
        "accept-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release");
    assert!(matches!(
        outcome(&frames, "stale"),
        Some(Outcome::Rejected { .. })
    ));
    assert_eq!(canonical_count(&h), 0);
}

/// A reopened journal answers a same-ID retry without republishing input; an
/// ephemeral recipient instead keeps the same contract for its live lifetime.
#[test]
fn message_acceptance_restart_rebuilds_dedup_and_ephemeral_targets_are_supported() {
    let tmp = TempDir::new().expect("tempdir");
    let saved;
    {
        let mut h = quiet_provider_harness(tmp.path()).expect("harness");
        let target = ensure_test_user_agent(&mut h);
        let frames = bridge(&mut h);
        saved = request(&h, &target, "saved");
        submit(&mut h, saved.clone());
        assert_eq!(
            outcome(&frames, "saved"),
            Some(Outcome::Accepted { duplicate: false })
        );
        h.shutdown().expect("flush normal shutdown");
    }
    {
        let mut h = quiet_provider_harness_with_start_reason(
            tmp.path(),
            tau_proto::SessionStartReason::Resume,
        )
        .expect("reopen");
        let frames = bridge(&mut h);
        let mut retry = saved;
        retry.request_id = "restored".to_owned();
        retry.mode = tau_proto::MessageAcceptanceMode::ExistingOnly;
        submit(&mut h, retry);
        assert_eq!(
            outcome(&frames, "restored"),
            Some(Outcome::Accepted { duplicate: true })
        );
        assert_eq!(canonical_count(&h), 0);
    }
    let ephemeral_dir = TempDir::new().expect("ephemeral");
    let mut h = quiet_provider_harness_ephemeral(ephemeral_dir.path()).expect("ephemeral harness");
    let target = ensure_test_user_agent(&mut h);
    let frames = bridge(&mut h);
    let input = request(&h, &target, "ephemeral");
    submit(&mut h, input.clone());
    assert_eq!(
        outcome(&frames, "ephemeral"),
        Some(Outcome::Accepted { duplicate: false })
    );
    let mut retry = input;
    retry.request_id = "ephemeral-retry".to_owned();
    submit(&mut h, retry);
    assert_eq!(
        outcome(&frames, "ephemeral-retry"),
        Some(Outcome::Accepted { duplicate: true })
    );
}

/// Existing-only refusal is local to one attempt: it creates no input, but a
/// later admitted attempt may accept the same identity. Authority still applies
/// to retained duplicates, and unavailable history is not authoritative
/// absence.
#[test]
fn message_acceptance_existing_only_never_admits_new_input() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let target = ensure_test_user_agent(&mut h);
    let frames = bridge(&mut h);
    let mut input = request(&h, &target, "absent");
    input.mode = tau_proto::MessageAcceptanceMode::ExistingOnly;
    let baseline = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(target.as_str())
        .expect("history");
    let wakes = h.agent_runtime.agent_registry.agents[&target]
        .dispatch
        .pending_message_wakes
        .len();
    submit(&mut h, input.clone());
    assert!(matches!(
        outcome(&frames, "absent"),
        Some(Outcome::Rejected { .. })
    ));
    assert_eq!(canonical_count(&h), 0);
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&target]
            .dispatch
            .pending_message_wakes
            .len(),
        wakes
    );
    assert_eq!(
        h.session_runtime
            .agent_store
            .snapshot_agent_events_for_test(target.as_str())
            .expect("history"),
        baseline
    );

    input.mode = tau_proto::MessageAcceptanceMode::AcceptNew;
    input.request_id = "later-admitted".to_owned();
    submit(&mut h, input.clone());
    assert_eq!(
        outcome(&frames, "later-admitted"),
        Some(Outcome::Accepted { duplicate: false })
    );
    input.mode = tau_proto::MessageAcceptanceMode::ExistingOnly;
    input.request_id = "quota-retry".to_owned();
    submit(&mut h, input.clone());
    assert_eq!(
        outcome(&frames, "quota-retry"),
        Some(Outcome::Accepted { duplicate: true })
    );
    let accepted_count = canonical_count(&h);
    let route = h
        .agent_runtime
        .agent_registry
        .agent_routes
        .remove(&target)
        .expect("loaded route");
    for mode in [
        tau_proto::MessageAcceptanceMode::AcceptNew,
        tau_proto::MessageAcceptanceMode::ExistingOnly,
    ] {
        let mut unavailable = input.clone();
        unavailable.mode = mode;
        unavailable.request_id = format!("unavailable-{mode:?}");
        let correlation = unavailable.request_id.clone();
        submit(&mut h, unavailable);
        assert!(matches!(
            outcome(&frames, &correlation),
            Some(Outcome::Unknown { .. })
        ));
    }
    h.agent_runtime
        .agent_registry
        .agent_routes
        .insert(target.clone(), route);
    input.request_id = "revoked".to_owned();
    h.extensions
        .entries
        .get_mut("accept-bridge")
        .expect("bridge")
        .peer_capabilities
        .clear();
    submit(&mut h, input);
    assert!(matches!(
        outcome(&frames, "revoked"),
        Some(Outcome::Rejected { .. })
    ));
    assert_eq!(canonical_count(&h), accepted_count);
}

/// Existing-only lookup must observe earlier intercepted acceptance or its
/// definitive failure. Reversing request order may refuse first, then accept;
/// an earlier refusal never reserves an ID or constrains a future attempt.
#[test]
fn message_acceptance_existing_only_observes_serialized_pending_outcomes() {
    use tau_proto::MessageAcceptanceMode::{AcceptNew, ExistingOnly};
    for (first_mode, reject_first) in [(AcceptNew, false), (AcceptNew, true), (ExistingOnly, false)]
    {
        let tmp = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(tmp.path()).expect("harness");
        let target = ensure_test_user_agent(&mut h);
        let frames = bridge(&mut h);
        connect_test_tool(&mut h, "accept-interceptor");
        h.handle_extension_event(
            "accept-interceptor",
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(
                    tau_proto::EventName::MESSAGE_DELIVERED,
                )],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("intercept");
        let mut first = request(&h, &target, "first");
        first.mode = first_mode;
        let mut second = first.clone();
        second.request_id = "second".to_owned();
        second.mode = if first_mode == AcceptNew {
            ExistingOnly
        } else {
            AcceptNew
        };
        submit(&mut h, first);
        submit(&mut h, second);
        assert_eq!(outcome(&frames, "first"), None);
        assert_eq!(outcome(&frames, "second"), None);
        assert_eq!(canonical_count(&h), 0);
        if reject_first {
            reject_next_semantic_admission(&h);
        }
        for _ in 0..2 {
            h.handle_extension_event(
                "accept-interceptor",
                TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                    action: InterceptAction::Pass(None),
                })),
            )
            .expect("release queued attempt");
        }
        if first_mode == ExistingOnly {
            assert!(matches!(
                outcome(&frames, "first"),
                Some(Outcome::Rejected { .. })
            ));
            assert_eq!(
                outcome(&frames, "second"),
                Some(Outcome::Accepted { duplicate: false })
            );
        } else if reject_first {
            assert!(matches!(
                outcome(&frames, "first"),
                Some(Outcome::Rejected { .. })
            ));
            assert!(matches!(
                outcome(&frames, "second"),
                Some(Outcome::Rejected { .. })
            ));
        } else {
            assert_eq!(
                outcome(&frames, "first"),
                Some(Outcome::Accepted { duplicate: false })
            );
            assert_eq!(
                outcome(&frames, "second"),
                Some(Outcome::Accepted { duplicate: true })
            );
        }
        assert_eq!(canonical_count(&h), usize::from(!reject_first));
    }
}
