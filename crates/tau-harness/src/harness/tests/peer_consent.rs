//! A restored local offer remains inspectable and revocable with no remote
//! process. Only the actual current main may change it.

use std::sync::atomic::AtomicBool;

use serde_json::json;
use tau_proto::channel_route::RouteMember;
use tau_proto::peer_consent::*;

use super::channel_route::control;
use super::*;
use crate::harness::peer_consent_control::Pending;

pub(super) fn connect(h: &mut Harness, caller: &AgentId, args: serde_json::Value) -> ToolCallId {
    let call = AgentToolCall {
        call_ref: None,
        id: tau_proto::ObservationId::random().to_string().into(),
        tool_type: tau_proto::ToolType::Function,
        name: ToolName::new("session_connect"),
        arguments: tau_proto::json_to_cbor(&args),
    };
    h.ensure_harness_owned_tool_tracking(caller, &call, &call.name);
    let started = tau_proto::ToolStarted {
        model_visible_name: None,
        call_id: call.id.clone(),
        tool_name: call.name.clone(),
        arguments: call.arguments.clone(),
        agent_id: caller.clone(),
        originator: tau_proto::PromptOriginator::User,
        parent_call_id: None,
        invocation_policy: Default::default(),
    };
    assert!(crate::InternalToolHost::new(h).try_handle_channel_route(&started));
    call.id
}

#[test]
fn peer_consent_offline_revoke_checks_caller_generation_and_local_commit() {
    let dir = TempDir::new().expect("dir");
    let mut h = quiet_provider_harness(dir.path()).expect("harness");
    configure_main_role(&mut h, "engineer");
    let main = h.ensure_main_agent().expect("main").expect("available");
    let worker =
        h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), "engineer");
    let remote = PeerEndpoint {
        session: "offline-peer".parse().expect("session"),
        main: RouteMember {
            agent: "remote-main".parse().expect("agent"),
            creation: tau_proto::ObservationId::random(),
        },
    };
    let probe = PeerConsentProbe {
        directions: None,
        worker: None,
        lane: None,
        request: tau_proto::ObservationId::random(),
        counterparty: remote.clone(),
    };
    let local = h
        .peer_consent_snapshot(&probe)
        .endpoint
        .expect("eligible main");
    let offer = PeerOffer {
        owner: local.clone(),
        peer: remote,
        generation: tau_proto::ObservationId::random(),
    };
    let fact = Event::SessionPeerConsentChanged(Box::new(SessionPeerConsentChanged {
        offer: offer.clone(),
        decision: PeerDecision::Offer,
    }));
    h.publish_event(Some(super::super::harness_connection_id()), fact.clone());
    assert!(
        h.peer_consent_snapshot(&probe).consent.is_none(),
        "publication requires live intent"
    );
    h.session_runtime
        .store
        .append_session_event(local.session.as_str(), None, fact)
        .expect("seed durable decision");
    let revoke = |h: &mut Harness, caller: &AgentId, generation: tau_proto::ObservationId| {
        connect(
            h,
            caller,
            serde_json::json!({"operation":"revoke", "peer":"&offline-peer","generation":generation}),
        );
    };
    revoke(&mut h, &worker, offer.generation);
    revoke(&mut h, &main, tau_proto::ObservationId::random());
    assert_eq!(
        h.peer_consent_snapshot(&probe)
            .consent
            .expect("unmodified")
            .local,
        offer
    );
    revoke(&mut h, &main, offer.generation);
    assert!(h.peer_consent_snapshot(&probe).consent.is_none());
    h.shutdown().expect("shutdown");
}

/// A fresh callback must echo the entire pending operation exactly once.
#[test]
fn peer_probe_callback_checks_operation_and_consumes_the_live_request() {
    use tau_proto::{PeerProbeOrigin, PeerSessionProbe};
    let dir = TempDir::new().expect("dir");
    let mut h = quiet_provider_harness(dir.path()).expect("harness");
    let (server, client) = UnixStream::pair().expect("pair");
    client
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("timeout");
    let connection = h.accept_client(server).expect("peer");
    let mut output = HarnessOutputReader::new(BufReader::new(client));
    h.peer_messaging
        .external_message_peers
        .insert(connection.clone());
    h.peer_messaging
        .external_message_peer_versions
        .insert(connection.clone(), tau_proto::PROTOCOL_VERSION);
    let access = h.peer_access(PeerDirections::Outgoing);
    let caller = h.session_runtime.current_session_id.clone();
    let target: tau_proto::SessionId = "target".parse().expect("id");
    let canceled = Arc::new(AtomicBool::new(false));
    for wrong in [true, false] {
        let request = tau_proto::ObservationId::random();
        let probe = PeerConsentProbe {
            request,
            directions: Some(PeerDirections::Outgoing),
            counterparty: PeerEndpoint {
                session: caller.clone(),
                main: RouteMember {
                    agent: "origin".parse().expect("main"),
                    creation: tau_proto::ObservationId::random(),
                },
            },
            worker: None,
            lane: None,
        };
        let _guard = access.register(
            request.to_string(),
            target.clone(),
            Some(Box::new(probe.clone())),
            Instant::now() + Duration::from_secs(5),
            &canceled,
        );
        let confirmation = PeerSessionProbe {
            session_id: caller.clone(),
            request_id: request.to_string(),
            origin: Some(PeerProbeOrigin::Confirm {
                target: target.clone(),
                probe: (!wrong).then_some(Box::new(probe)),
            }),
        };
        for attempt in 0..2 {
            h.handle_session_probe(&connection, confirmation.clone());
            let Some(HarnessOutputMessage::PeerSessionProbeResult(result)) =
                output.read_message().expect("answer")
            else {
                panic!("expected probe answer")
            };
            assert_eq!(result.available, !wrong && attempt == 0);
            assert!(!result.incomplete);
        }
    }
    h.shutdown().expect("shutdown");
}

fn lookup(h: &Harness) -> tau_proto::ObservationId {
    let Some(Pending::Lookup(_, _, request, _)) = h.peer_messaging.consent_controls.last() else {
        panic!("expected a new lookup")
    };
    *request
}

fn observe(h: &mut Harness, request: tau_proto::ObservationId, peer: &str, actor: Option<&str>) {
    let member = |name: &str| RouteMember {
        agent: name.parse().expect("actor"),
        creation: tau_proto::ObservationId::random(),
    };
    h.peer_consent_observed(
        request,
        Ok(PeerConsentSnapshot {
            request,
            endpoint: Some(PeerEndpoint {
                session: peer.parse().expect("peer"),
                main: member("owner"),
            }),
            consent: None,
            member: actor.map(member),
            selection: None,
            worker_selection: None,
        }),
    );
}

fn rejected(h: &Harness, call: &ToolCallId) -> bool {
    event_log_events(h)
        .iter()
        .any(|e| matches!(e, Event::ToolError(error) if &error.call_id == call))
}

#[test]
fn independent_peer_controls_complete_out_of_order() {
    let dir = TempDir::new().expect("dir");
    let mut h = quiet_provider_harness(dir.path()).expect("harness");
    configure_main_role(&mut h, "engineer");
    let main = h.ensure_main_agent().expect("main").expect("available");
    let worker =
        h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), "engineer");

    // Leave the real socket completions queued and supply observations in
    // reverse.
    let offer = json!({"operation":"offer","peer":"&other"});
    let first = connect(&mut h, &main, offer.clone());
    let other = lookup(&h);
    let duplicate = connect(&mut h, &main, offer);
    assert!(rejected(&h, &duplicate));
    connect(
        &mut h,
        &main,
        json!({"operation":"offer","peer":"&reports"}),
    );
    let reports = lookup(&h);
    connect(
        &mut h,
        &main,
        json!({"operation":"inspect","peer":"&reports"}),
    );
    let inspect = lookup(&h);
    assert_eq!(h.peer_messaging.consent_controls.len(), 3);
    observe(&mut h, inspect, "reports", None);
    observe(&mut h, reports, "reports", None);
    h.peer_consent_observed(reports, Err("duplicate"));
    assert_eq!(h.live_route_control_owner(&first), Some(&main));
    let generation = h.peer_intents()[0].local.generation;
    let revoke = json!({"operation":"revoke","peer":"&reports","generation":generation});
    let forward = |actor: &str| json!({"operation":"forward","source":format!("&reports/@{actor}"),"target":worker,"purpose":"Handle reports"});
    control(&mut h, &main, forward("alice"));
    let alice = lookup(&h);
    control(&mut h, &main, forward("bob"));
    let bob = lookup(&h);
    assert_eq!(h.peer_messaging.consent_controls.len(), 3);
    assert!(h.has_peer_lane_obligation(&worker));
    let conflict = control(
        &mut h,
        &main,
        json!({"operation":"deny","source":"&reports/@alice"}),
    );
    assert!(rejected(&h, &conflict));
    let blocked = connect(&mut h, &main, revoke.clone());
    assert!(rejected(&h, &blocked));
    control(
        &mut h,
        &main,
        json!({"operation":"deny","source":"&reports/@carol"}),
    );
    observe(&mut h, bob, "reports", Some("bob"));
    observe(&mut h, bob, "reports", Some("bob"));
    observe(&mut h, alice, "reports", Some("alice"));
    assert_eq!(h.peer_lanes().len(), 3);
    connect(&mut h, &main, revoke);
    assert!(h.peer_intents().is_empty());
    observe(&mut h, other, "other", None);
    assert_eq!(h.peer_intents()[0].local.peer.session.as_str(), "other");
    assert!(h.peer_messaging.consent_controls.is_empty());
    assert_eq!(h.live_route_control_owner(&first), None);
    h.shutdown().expect("shutdown");
}

#[test]
fn shutdown_cancels_all_peer_lookups_and_fences_late_observations() {
    let dir = TempDir::new().expect("dir");
    let mut h = quiet_provider_harness(dir.path()).expect("harness");
    configure_main_role(&mut h, "engineer");
    let main = h.ensure_main_agent().expect("main").expect("available");
    let lookups = ["one", "two"].map(|peer| {
        connect(&mut h, &main, json!({"operation":"offer","peer":peer}));
        let Some(Pending::Lookup(_, _, request, cancel)) = h.peer_messaging.consent_controls.last()
        else {
            panic!("expected lookup")
        };
        (peer, *request, cancel.clone())
    });
    h.shutdown().expect("shutdown");
    for (peer, request, cancel) in lookups {
        assert!(cancel.load(std::sync::atomic::Ordering::Acquire));
        observe(&mut h, request, peer, None);
    }
    assert!(h.peer_intents().is_empty());
}

#[test]
fn parked_peer_publications_hold_only_their_own_reservations_up_to_the_limit() {
    let dir = TempDir::new().expect("dir");
    let mut h = quiet_provider_harness(dir.path()).expect("harness");
    configure_main_role(&mut h, "engineer");
    let main = h.ensure_main_agent().expect("main").expect("available");
    super::peer_workers::park_peer_publications(&mut h);
    for peer in ["first", "second"] {
        connect(&mut h, &main, json!({"operation":"offer","peer":peer}));
        let id = lookup(&h);
        observe(&mut h, id, peer, None);
    }
    let deny = |h: &mut Harness, source: &str| {
        control(h, &main, json!({"operation":"deny","source":source}))
    };
    let consent_conflict = deny(&mut h, "&second");
    let retired = deny(&mut h, "&reports/@retired");
    let lane_conflict = deny(&mut h, "&reports/@retired");
    for i in 0..61 {
        deny(&mut h, &format!("&reports/@actor-{i}"));
    }
    let overflow = deny(&mut h, "&extra");
    assert_eq!(h.peer_messaging.consent_controls.len(), 64);
    assert!(h.peer_intents().is_empty());
    assert!(h.peer_lanes().is_empty());

    // Retire one caller between selection and commit. Its queued mutation
    // must fail revalidation without consuming any other continuation.
    h.tool_routing.tool_runtime.tool_agents.remove(&retired);
    h.handle_extension_event(
        "gate",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("unpark");
    assert!(h.peer_messaging.consent_controls.is_empty());
    for call in [consent_conflict, lane_conflict, overflow] {
        assert!(rejected(&h, &call));
    }
    assert_eq!(h.peer_intents().len(), 2);
    assert_eq!(h.peer_lanes().len(), 61);
    deny(&mut h, "&extra");
    assert_eq!(h.peer_lanes().len(), 62);
    h.shutdown().expect("shutdown");
}

/// Distinct queued rules compete for the final slot at publication, not at
/// lookup.
#[test]
fn peer_lane_limit_reports_the_losing_publication_and_allows_replacement() {
    use tau_core::SessionStoreError;
    use tau_proto::peer_lane::SessionPeerLaneChanged;

    let dir = TempDir::new().expect("dir");
    let mut h = quiet_provider_harness(dir.path()).expect("harness");
    configure_main_role(&mut h, "engineer");
    let main = h.ensure_main_agent().expect("main").expect("available");
    let session = h.session_runtime.current_session_id.clone();
    let deny = |h: &mut Harness, peer: &str| {
        control(
            h,
            &main,
            json!({"operation":"deny","source":format!("&{peer}")}),
        )
    };
    deny(&mut h, "seed");
    let mut lane = h.peer_lanes()[0].clone();
    let assign =
        |lane| Event::SessionPeerLaneChanged(Box::new(SessionPeerLaneChanged::Assign(lane)));
    for i in 1..255 {
        lane.peer = format!("seed-{i}").parse().expect("peer");
        lane.assignment.generation = tau_proto::ObservationId::random();
        h.session_runtime
            .store
            .append_session_event(session.as_str(), None, assign(lane.clone()))
            .expect("seed slot");
    }

    super::peer_workers::park_peer_publications(&mut h);
    let first = deny(&mut h, "first");
    let second = deny(&mut h, "second");
    assert_eq!(h.peer_lanes().len(), 255);
    assert_eq!(h.peer_messaging.consent_controls.len(), 2);
    h.handle_extension_event(
        "gate",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("unpark");
    assert!(h.peer_messaging.consent_controls.is_empty());
    assert_eq!(h.peer_lanes().len(), 256);
    assert!(!rejected(&h, &first));
    let winner = h
        .peer_lanes()
        .iter()
        .find(|l| l.peer.as_str() == "first")
        .expect("winner")
        .clone();
    let third = deny(&mut h, "third");
    for call in [second, third] {
        assert!(
            event_log_events(&h)
                .iter()
                .any(|e| matches!(e, Event::ToolError(error)
            if error.call_id == call && error.message.contains("peer lane limit")
                && error.message.contains("clear or replace")))
        );
    }

    lane.peer = "second".parse().expect("peer");
    lane.assignment.generation = tau_proto::ObservationId::random();
    for (peer, expected) in [
        (lane.peer.clone(), "limit reached (256)"),
        (session.clone(), "exact local session grant"),
    ] {
        lane.peer = peer;
        let err = h
            .session_runtime
            .store
            .append_session_event(session.as_str(), None, assign(lane.clone()))
            .expect_err("rejected");
        assert!(
            matches!(err, SessionStoreError::InvalidEvent { message } if message.contains(expected))
        );
    }
    deny(&mut h, "first");
    assert_eq!(h.peer_lanes().len(), 256);
    assert!(!h.peer_lanes().contains(&winner));
    control(
        &mut h,
        &main,
        json!({"operation":"delete","source":"&first"}),
    );
    assert_eq!(h.peer_lanes().len(), 255);
    deny(&mut h, "second");
    assert_eq!(h.peer_lanes().len(), 256);
    h.shutdown().expect("shutdown");
}
