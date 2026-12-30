use super::*;

/// Builds one retained source and replayable event stream without provider
/// work.
fn review_source(
    outbound: Option<tau_proto::ExternalAgentMessageRecipient>,
) -> (
    AgentTree,
    Vec<PersistedAgentEvent>,
    tau_proto::PeerMessageReviewReference,
) {
    let main = agent_id();
    let source = tau_proto::PeerMessageReviewReference {
        main_agent_id: main.clone(),
        durable_event_seq: 0,
    };
    let (sender, session, review) = match outbound {
        Some(recipient) => (
            other_agent_id(),
            None,
            tau_proto::PeerMessageReview::Outbound {
                pinned: None,
                recipient_session_id: "remote-session".parse().expect("session"),
                recipient,
            },
        ),
        None => (
            "remote-agent".parse().expect("agent"),
            Some("remote-session".parse().expect("session")),
            tau_proto::PeerMessageReview::Pending {
                intended_recipient: other_agent_id(),
            },
        ),
    };
    let event = Event::AgentMessageReceived(AgentMessageReceived {
        peer_address: None,
        intended_recipient: None,
        route_request: None,
        delivery_delay: None,
        message_id: "retained".parse().expect("message"),
        sender_id: sender,
        sender_session_id: session,
        cli_origin: None,
        recipient_id: main.clone(),
        kind: AgentMessageKind::Message,
        watch_provider_status: None,
        watch_work_status: None,
        watch_long_wait: None,
        watch_lifecycle: None,
        sender_notice: None,
        recipient_notice: None,
        peer_review: Some(review),
        message: "immutable original".to_owned().into(),
    });
    let record = record(0, event);
    (
        AgentTree::try_from_events(main, std::slice::from_ref(&record)).expect("source"),
        vec![record],
        source,
    )
}

/// Gives every transition its ordinary independent journal occurrence.
fn record(seq: u64, event: Event) -> PersistedAgentEvent {
    PersistedAgentEvent {
        trace_origin: None,
        observation_id: tau_proto::ObservationId::from_bytes([seq as u8; 16]),
        seq: PersistedAgentEventSeq::new(seq),
        source: None,
        event,
        parent: AgentEventParent::Root,
        fold_semantics: AgentJournalFoldSemantics::CommitOrder,
        recorded_at: UnixMicros::new(seq),
    }
}

/// Side-state decisions must preserve hidden source identity and exact
/// direction permissions without creating a provider-context node, live or
/// after replay.
#[test]
fn peer_review_scopes_are_exact_side_state_and_replayable() {
    use tau_proto::{PeerMessageReviewAction as Action, PeerMessageReviewAllow as Allow};
    for (allow, inbound, outbound) in [
        (Allow::Message, false, false),
        (Allow::Direction, true, false),
        (Allow::Conversation, true, true),
    ] {
        let (mut live, mut records, source) = review_source(None);
        let head = live.head();
        let decision = record(
            1,
            Event::PeerMessageReviewUpdated(tau_proto::PeerMessageReviewUpdated {
                source: source.clone(),
                action: Action::Approve {
                    allow,
                    notice: Some("scope guidance".to_owned()),
                },
            }),
        );
        assert_eq!(
            live.apply_persisted_record(&decision).expect("decision"),
            None
        );
        assert_eq!(live.head(), head, "decision must not move provider head");
        records.push(decision);
        let cold = AgentTree::try_from_events(agent_id(), &records).expect("replay");
        for tree in [&live, &cold] {
            let remote = "remote-agent".parse().expect("agent");
            let session = "remote-session".parse().expect("session");
            assert_eq!(
                tree.peer_review_permits(&other_agent_id(), &session, &remote, false),
                inbound
            );
            assert_eq!(
                tree.peer_review_permits(&other_agent_id(), &session, &remote, true),
                outbound
            );
            assert!(!tree.peer_review_permits(
                &other_agent_id(),
                &"another-session".parse().expect("session"),
                &remote,
                false
            ));
            assert!(!tree.peer_review_permits(
                &other_agent_id(),
                &session,
                &"another-agent".parse().expect("agent"),
                false
            ));
            assert!(tree.peer_review_source(&source).is_some());
            assert!(
                tree.validate_event(&Event::PeerMessageReviewUpdated(
                    tau_proto::PeerMessageReviewUpdated {
                        source: source.clone(),
                        action: Action::Reject {
                            notice: "changed mind".to_owned()
                        },
                    }
                ))
                .is_err(),
                "decision cannot be replaced"
            );
        }
    }
}

/// An unresolved remote main grants nothing until authenticated acceptance pins
/// one exact endpoint. Replay cannot reinterpret the alias or bind a
/// replacement.
#[test]
fn peer_review_bare_scope_binds_once_only_after_acceptance() {
    for pending_review in [false, true] {
        check_bare_acceptance(pending_review);
    }
}

fn check_bare_acceptance(pending_review: bool) {
    use tau_proto::{PeerMessageReviewAction as Action, PeerMessageReviewAllow as Allow};
    let (mut live, mut records, source) = review_source(Some(
        tau_proto::ExternalAgentMessageRecipient::BareEntrypoint,
    ));
    let remote = "resolved-main".parse().expect("agent");
    let session = "remote-session".parse().expect("session");
    let decision = record(
        1,
        Event::PeerMessageReviewUpdated(tau_proto::PeerMessageReviewUpdated {
            source: source.clone(),
            action: Action::Approve {
                allow: Allow::Conversation,
                notice: None,
            },
        }),
    );
    live.apply_persisted_record(&decision).expect("decision");
    records.push(decision);
    assert!(!live.peer_review_permits(&other_agent_id(), &session, &remote, true));
    assert_eq!(
        live.peer_review_bound_main(&other_agent_id(), &session),
        None
    );
    let receipt = record(
        2,
        Event::PeerMessageReviewUpdated(tau_proto::PeerMessageReviewUpdated {
            source: source.clone(),
            action: Action::Sent {
                recipient_id: remote.clone(),
                pending_review,
            },
        }),
    );
    live.apply_persisted_record(&receipt).expect("acceptance");
    records.push(receipt);
    let cold = AgentTree::try_from_events(agent_id(), &records).expect("replay");
    for tree in [&live, &cold] {
        assert_eq!(
            tree.peer_review_sent_pending_review(&source),
            Some(pending_review)
        );
        assert!(tree.peer_review_permits(&other_agent_id(), &session, &remote, false));
        assert!(tree.peer_review_permits(&other_agent_id(), &session, &remote, true));
        assert_eq!(
            tree.peer_review_bound_main(&other_agent_id(), &session),
            Some(&remote)
        );
        assert!(
            tree.validate_event(&Event::PeerMessageReviewUpdated(
                tau_proto::PeerMessageReviewUpdated {
                    source: source.clone(),
                    action: Action::Sent {
                        recipient_id: "replacement".parse().expect("agent"),
                        pending_review: false
                    },
                }
            ))
            .is_err()
        );
    }
}

/// Rejection is durable without granting a pair; local notice receipt survives
/// replay and prevents a retry from duplicating explanatory context.
#[test]
fn peer_review_rejection_and_separate_notice_survive_replay() {
    let (mut main, mut records, source) = review_source(None);
    let decision = record(
        1,
        Event::PeerMessageReviewUpdated(tau_proto::PeerMessageReviewUpdated {
            source: source.clone(),
            action: tau_proto::PeerMessageReviewAction::Reject {
                notice: "Not permitted.".to_owned(),
            },
        }),
    );
    main.apply_persisted_record(&decision).expect("rejection");
    records.push(decision);
    let cold = AgentTree::try_from_events(agent_id(), &records).expect("replay");
    for tree in [&main, &cold] {
        assert_eq!(
            tree.peer_review_decision(&source),
            Some(&tau_proto::PeerMessageReviewAction::Reject {
                notice: "Not permitted.".to_owned()
            })
        );
    }
    assert!(!cold.peer_review_permits(
        &other_agent_id(),
        &"remote-session".parse().expect("session"),
        &"remote-agent".parse().expect("agent"),
        false
    ));
    let notice = Event::AgentMessageReceived(AgentMessageReceived {
        peer_address: None,
        intended_recipient: None,
        route_request: None,
        delivery_delay: None,
        message_id: "notice".parse().expect("message"),
        sender_id: agent_id(),
        sender_session_id: None,
        cli_origin: None,
        recipient_id: other_agent_id(),
        kind: AgentMessageKind::Message,
        watch_provider_status: None,
        watch_work_status: None,
        watch_long_wait: None,
        watch_lifecycle: None,
        sender_notice: None,
        recipient_notice: None,
        message: "Not permitted.".to_owned().into(),
        peer_review: Some(tau_proto::PeerMessageReview::Notice {
            source: source.clone(),
            allow: None,
        }),
    });
    let worker = AgentTree::try_from_events(other_agent_id(), &[record(0, notice.clone())])
        .expect("notice replay");
    assert!(worker.has_peer_review_notice(&source));
    assert!(worker.validate_event(&notice).is_err());
    assert!(
        !worker.has_peer_review_receipt(&source),
        "notice must not claim delivery of the original"
    );
}
