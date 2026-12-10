//! A restored local offer remains inspectable and revocable with no remote
//! process. Only the actual current main may change it.

use tau_proto::channel_route::RouteMember;
use tau_proto::peer_consent::*;

use super::*;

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
        let call = AgentToolCall {
            call_ref: None,
            id: tau_proto::ObservationId::random().to_string().into(),
            tool_type: tau_proto::ToolType::Function,
            name: ToolName::new("session_connect"),
            arguments: tau_proto::json_to_cbor(
                &serde_json::json!({"operation":"revoke", "peer":"&offline-peer","generation":generation}),
            ),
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
