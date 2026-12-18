//! A restored local offer remains inspectable and revocable with no remote
//! process. Only the actual current main may change it.

use std::sync::atomic::AtomicBool;

use tau_proto::channel_route::RouteMember;
use tau_proto::peer_consent::*;

use super::*;

pub(super) fn connect(h: &mut Harness, caller: &AgentId, args: serde_json::Value) {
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
