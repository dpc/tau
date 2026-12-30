use tau_config::settings::AgentTraceExportPolicy;

use super::*;

#[test]
fn reported_status_normalizes_only_accepted_trailers() {
    use tau_proto::response_trailer::{OmittedText, provider_output};
    use tau_proto::{ContentPart, ContextItem, ContextRole, MessageItem};

    let retained = "tau-status: blocked - Quoted example\nordinary prose";
    let output = [ContextItem::Message(MessageItem {
        provider_content: vec![],
        role: ContextRole::Assistant,
        content: vec![ContentPart::Text {
            text: retained.into(),
        }],
        phase: None,
        responses_raw_json: None,
    })];
    assert_eq!(reported::last_report(&output, &[]), None);

    let at_limit = "é".repeat(80);
    for (title, padding) in [
        (at_limit.as_str(), "\u{2063}"),
        ("Finished", "\u{2063}\u{2063}\u{1}"),
    ] {
        let removed =
            format!("\n\ntau-status: working - Previous\ntau-status: done - {title}{padding}\n");
        let accepted = [OmittedText {
            item: 0,
            part: 0,
            offset: retained.len(),
            text: removed.clone(),
        }];
        assert_eq!(
            reported::last_report(&output, &accepted),
            Some(format!("done - {title}"))
        );
        let history = provider_output(&output, &accepted);
        let ContextItem::Message(message) = &history[0] else {
            panic!("expected an assistant message");
        };
        assert_eq!(
            message.content,
            [ContentPart::Text {
                text: format!("{retained}{removed}")
            }]
        );
    }
}

#[test]
fn merge_preserves_local_order_and_bounds_complete_rows() {
    let lines = (0..300).map(|i| (i, format!("event {i}"))).collect();
    let log = merge(vec![
        lines,
        VecDeque::from([(350, "late start".into()), (1, "regressed finish".into())]),
    ]);
    assert!(log.starts_with("[earlier lines omitted]"));
    assert!(log.ends_with("70-01-01T00:00:00Z late start\n70-01-01T00:00:00Z regressed finish\n"));
    assert_eq!(log.lines().count(), 129);
}

/// Mixed-scope journals deliberately contain the same candidate edge in both
/// allowed and disallowed forms. Neither candidate IDs nor a session qualifier
/// authorize an edge or the source occurrences on the acknowledged branch.
#[test]
fn summary_interleaves_only_authorized_descendants_and_inputs() {
    use tau_proto::{AgentCreator, PromptSubmissionSource as Source};
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut store = tau_core::AgentStore::open_fixture(tmp.path()).expect("store");
    let local = SessionId::parse("local").expect("session");
    let remote = SessionId::parse("other").expect("session");
    let engineer = AgentId::parse("engineer").expect("engineer");
    let reviewer = AgentId::parse("reviewer").expect("reviewer");
    let hidden = AgentId::parse("hidden").expect("hidden");
    let leaf = AgentId::parse("leaf").expect("leaf");
    for (id, parent, creation_session) in [
        (&engineer, None, &local),
        (&reviewer, Some(&engineer), &local),
        (&hidden, Some(&engineer), &remote),
        (&leaf, Some(&hidden), &local),
    ] {
        store.bind_trace_origin(creation_session.clone(), Path::new("/private"));
        store
            .append_agent_event(
                id.as_str(),
                None,
                Event::AgentStarted(tau_proto::AgentStarted {
                    agent_id: id.clone(),
                    creator: Some(parent.map_or(AgentCreator::User, |p| AgentCreator::Agent {
                        agent_id: p.clone(),
                        session_id: local.clone(),
                    })),
                    parent_agent: None,
                    role: "fixture".into(),
                    metadata: vec![],
                    display_name: None,
                    ephemeral: false,
                }),
            )
            .expect("creation");
    }
    let t = 1_786_000_000_000_000u64;
    let mut turn = |id: &AgentId, session: &SessionId, first, last, source: Source| {
        use tau_proto::*;
        let prompt = AgentPromptId::parse(format!("p-{id}-{first}")).expect("prompt");
        let turn_id = AgentOuterTurnId::for_prompt(&prompt);
        use tau_core::AgentEventParent::{InheritHead, Under};
        let mut append_at = |parent, s: &SessionId, event: Event, time: u64| {
            store.bind_trace_origin(
                s.clone(),
                if *s == local {
                    Path::new("/work")
                } else {
                    Path::new("/private")
                },
            );
            store
                .append_agent_event_at(
                    id.as_str(),
                    None,
                    parent,
                    event,
                    UnixMicros::new(t + time * 1_000_000),
                )
                .expect("valid fixture")
        };
        let input = |source| {
            Event::AgentPromptSubmitted(AgentPromptSubmitted {
                agent_id: id.clone(),
                inference_activation: true,
                submission_source: source,
                text: "secret text".into(),
                trusted_internal_spans: vec![],
                internal_content: None,
                delayed: false,
                message_class: PromptMessageClass::User,
                internal_kind: None,
                originator: PromptOriginator::User,
                display_name: None,
                ctx_id: None,
            })
        };
        // An authorized human at the cut and another on a sibling both
        // outrank the watch, but neither belongs to the activation window.
        let activation_cut = if id == &reviewer {
            let cut = append_at(InheritHead, session, input(Source::HumanUi), first)
                .folded_node_id
                .expect("cut node");
            append_at(InheritHead, session, input(Source::HumanUi), first);
            AgentHead::Node(cut)
        } else {
            AgentHead::Root
        };
        let parent = match activation_cut {
            AgentHead::Root => InheritHead,
            AgentHead::Node(cut) => Under(cut),
        };
        let first_node = append_at(parent, &remote, input(Source::HumanUi), first)
            .folded_node_id
            .expect("first node");
        let mut append = |s: &SessionId, event, time| append_at(InheritHead, s, event, time);
        let _ = append(session, input(Source::HarnessInternal), first);
        let last_input = if id == &reviewer {
            let _ = append(session, watch(id, session, true), first);
            watch(id, session, false)
        } else {
            let _ = append(session, output(id, session, false), first);
            if id == &engineer {
                output(id, session, true)
            } else {
                input(source)
            }
        };
        let last_node = append(session, last_input, first)
            .folded_node_id
            .expect("last node");
        append(
            session,
            Event::AgentInferenceDispatchStarted(AgentInferenceDispatchStarted {
                agent_id: id.clone(),
                transaction_id: None,
                agent_prompt_id: prompt.clone(),
                through: AgentHead::Node(last_node),
                activation_cut,
                model: "test/model".into(),
                operation: PromptOperation::Inference,
                output_length_continuation: None,
            }),
            first,
        );
        append(
            session,
            Event::AgentOuterTurnStarted(AgentOuterTurnStarted {
                agent_id: id.clone(),
                session_id: session.clone(),
                outer_turn_id: turn_id.clone(),
                agent_prompt_id: prompt,
                runtime_id: AccountingRuntimeId::parse("runtime").expect("runtime"),
                activation: AgentOuterTurnActivation::Journal {
                    occurrence: AgentHead::Node(first_node),
                },
            }),
            first,
        );
        append(
            session,
            Event::AgentOuterTurnFinished(AgentOuterTurnFinished {
                agent_id: id.clone(),
                session_id: session.clone(),
                outer_turn_id: turn_id,
                disposition: AgentOuterTurnDisposition::Settled,
                automatic_compaction_decision: None,
            }),
            last,
        );
    };
    turn(&engineer, &local, 1, 30, Source::DelegatedTask);
    turn(
        &reviewer,
        &local,
        5,
        20,
        Source::Extension {
            name: "alarm".parse().expect("extension name"),
            timer_fired: true,
        },
    );
    turn(&hidden, &local, 6, 7, Source::HumanUi);
    turn(&leaf, &local, 8, 9, Source::HumanUi);
    drop(store);
    let edges = vec![
        (engineer.clone(), reviewer.clone()),
        (engineer.clone(), hidden.clone()),
        (hidden.clone(), leaf.clone()),
    ];
    let summary = scoped_turn_summary(
        tmp.path(),
        &engineer,
        &local,
        AgentTraceExportPolicy::default().for_reader(Path::new("/reader")),
        None,
        &edges,
    )
    .expect("summary");
    let lines = summary.lines().collect::<Vec<_>>();
    assert_eq!(lines.len(), 4, "{summary}");
    assert!(
        lines[0].contains("start: engineer; wake: extension output (build)"),
        "{summary}"
    );
    assert!(lines[1].contains("start: reviewer; wake: watch engineer"));
    assert!(lines[2].contains("end: reviewer; status: unknown") && lines[2].ends_with("wall: 15s"));
    assert!(lines[3].contains("end: engineer; status: unknown") && lines[3].ends_with("wall: 29s"));
    assert!(!summary.contains("secret text"));
    assert!(
        scoped_turn_summary(
            tmp.path(),
            &engineer,
            &remote,
            AgentTraceExportPolicy::default().for_reader(Path::new("/reader")),
            Some(&local),
            &edges
        )
        .is_err()
    );
    let policy: AgentTraceExportPolicy = serde_json::from_value(serde_json::json!({
        "by_reader": [{"project_root": "/reader", "allow_project_roots": ["/work"]}],
        "by_writer": [{"project_root": "/work", "deny_project_roots": ["/private"]}]
    }))
    .expect("project-pair policy");
    assert!(
        scoped_turn_summary(
            tmp.path(),
            &engineer,
            &remote,
            policy.for_reader(Path::new("/other-reader")),
            Some(&local),
            &[]
        )
        .is_err()
    );
    let external = scoped_turn_summary(
        tmp.path(),
        &engineer,
        &remote,
        policy.for_reader(Path::new("/reader")),
        Some(&local),
        &[],
    )
    .expect("qualified root");
    assert_eq!(external.lines().count(), 2);
    assert!(external.contains("wake: extension output (build)"));
    assert!(
        scoped_turn_summary(
            tmp.path(),
            &engineer,
            &local,
            policy.for_reader(Path::new("/reader")),
            Some(&remote),
            &[]
        )
        .is_err()
    );
}

fn watch(id: &AgentId, session: &SessionId, initial: bool) -> Event {
    use tau_proto::*;
    Event::AgentMessageReceived(AgentMessageReceived {
        delivery_delay: None,
        peer_address: None,
        intended_recipient: None,
        route_request: None,
        peer_review: None,
        message_id: AgentMessageId::parse(format!("watch-{initial}")).expect("message"),
        sender_id: AgentId::parse(if initial { "passive" } else { "engineer" }).expect("sender"),
        sender_session_id: None,
        cli_origin: None,
        recipient_id: id.clone(),
        kind: AgentMessageKind::WatchWorkStatus,
        watch_provider_status: None,
        watch_work_status: Some(AgentWatchWorkStatusNotification {
            session_id: session.clone(),
            subscription_id: "watch".into(),
            status_epoch: AgentWorkStatusEpoch::from_raw(1),
            work_status: WorkStatusSnapshot::default(),
            initial,
        }),
        watch_long_wait: None,
        watch_lifecycle: None,
        sender_notice: None,
        recipient_notice: None,
        message: "fixture".into(),
    })
}

fn output(id: &AgentId, session: &SessionId, active: bool) -> Event {
    use tau_proto::*;
    let publisher = if active { "build" } else { "passive" };
    Event::AgentPassiveContextAppended(AgentPassiveContextAppended {
        agent_id: id.clone(),
        session_id: session.clone(),
        inference_activation: active,
        publisher: publisher.parse().expect("publisher"),
        operation_id: format!("op-{active}"),
        kind: Default::default(),
        text: EXTENSION_OUTPUT_PAYLOAD_ENVELOPE
            .render_attributed(&[("publisher", publisher.into())], "fixture")
            .expect("envelope"),
        body_identity: None,
    })
}
