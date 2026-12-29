//! Worker delivery rechecks connection decisions at selection, callback and
//! commit.
use tau_proto::channel_route::{RouteAssignment, RouteMember};
use tau_proto::peer_consent::*;
use tau_proto::peer_lane::{
    DirectPeerRequest, PeerLane, PeerLaneAuthority, PeerSessionRule, SessionPeerLaneChanged,
};
use tau_proto::{
    ExternalAgentMessageAuthRequest, ExternalAgentMessageRecipient as Recipient,
    ExternalAgentMessageRequest, ObservationId, SessionStartReason,
};

use super::*;
use crate::HarnessStorageMode;
use crate::harness::peer_consent_control::Pending;
use crate::harness::peer_messaging::ActivePeerSend;
use crate::harness::{PendingExternalAgentMessageAuth, Submission};

struct Side {
    h: Harness,
    owner: PeerEndpoint,
    worker: RouteMember,
}

impl Side {
    fn new(dir: &TempDir, name: &str) -> Self {
        let mut h = quiet_provider_harness_for_with_start_reason_and_storage_mode(
            name,
            dir.path().join(name),
            SessionStartReason::Initial,
            HarnessStorageMode::Durable,
        )
        .expect("harness");
        configure_main_role(&mut h, "engineer");
        let main = h.ensure_main_agent().expect("main").expect("available");
        let session = h.session_runtime.current_session_id.clone();
        let worker = h.create_durable_user_agent(session.clone(), "engineer");
        let owner = PeerEndpoint {
            session,
            main: h.peer_member(&main).expect("main").0,
        };
        let worker = h.peer_member(&worker).expect("worker").0;
        Self { h, owner, worker }
    }

    fn commit(&mut self, event: Event) {
        self.h
            .session_runtime
            .store
            .append_session_event(self.owner.session.as_str(), None, event)
            .expect("fixture fact");
    }

    fn assign(&mut self, peer: &Side, default: bool) {
        let remote_main = peer.owner.main.clone();
        let authority = if default {
            PeerLaneAuthority::Session {
                session_rule: PeerSessionRule::Forward {
                    remote_main,
                    connection: self
                        .h
                        .current_peer_consent(&peer.owner.session)
                        .map(|local| {
                            (
                                local.local.generation,
                                peer.h
                                    .current_peer_consent(&self.owner.session)
                                    .expect("remote grant")
                                    .local
                                    .generation,
                            )
                        }),
                },
            }
        } else {
            PeerLaneAuthority::Independent {
                remote_main,
                source: peer.worker.clone(),
            }
        };
        let lane = PeerLane {
            session: self.owner.session.clone(),
            peer: peer.owner.session.clone(),
            authority,
            assignment: RouteAssignment {
                current: None,
                request: None,
                purpose: Some("Handle reports".to_owned().try_into().expect("purpose")),
                issuer: self.owner.main.clone(),
                target: self.worker.clone(),
                generation: ObservationId::random(),
            },
        };
        self.commit(Event::SessionPeerLaneChanged(Box::new(
            SessionPeerLaneChanged::Assign(lane),
        )));
    }

    fn decide(&mut self, peer: &Side, decision: PeerDecision) -> PeerOffer {
        let offer = self
            .h
            .current_peer_consent(&peer.owner.session)
            .map(|c| c.local.clone())
            .unwrap_or_else(|| PeerOffer {
                owner: self.owner.clone(),
                peer: peer.owner.clone(),
                generation: ObservationId::random(),
            });
        self.commit(Event::SessionPeerConsentChanged(Box::new(
            SessionPeerConsentChanged {
                offer: offer.clone(),
                decision,
            },
        )));
        offer
    }

    fn snapshot(&self, peer: &Side) -> PeerConsentSnapshot {
        let consent = self.h.current_peer_consent(&peer.owner.session).cloned();
        let selection = peer
            .h
            .current_peer_consent(&self.owner.session)
            .and_then(|grant| self.h.select_peer_lane(grant, &peer.worker));
        PeerConsentSnapshot {
            request: ObservationId::random(),
            endpoint: Some(self.owner.clone()),
            consent,
            member: None,
            selection,
            worker_selection: self.h.worker_landing(&peer.owner, &peer.worker),
        }
    }
}

fn pair(dir: &TempDir, default: bool) -> (Side, Side, ExternalAgentMessageRequest) {
    let mut a = Side::new(dir, "side-a");
    let mut b = Side::new(dir, "side-b");
    a.assign(&b, false);
    b.assign(&a, default);
    let request = ExternalAgentMessageRequest {
        request_id: "worker-send".into(),
        message_id: "worker-message".parse().expect("message"),
        capability: "capability".into(),
        sender_session_id: a.owner.session.clone(),
        sender_id: a.worker.agent.clone(),
        recipient_session_id: b.owner.session.clone(),
        recipient: Recipient::Exact(b.worker.agent.clone()),
        kind: tau_proto::AgentMessageKind::Message,
        delivery_delay: None,
        sender_notice: None,
        message: "worker input".to_owned().into(),
    };
    (a, b, request)
}

#[test]
fn worker_selection_requires_matching_decisions_even_with_a_session_default() {
    for default in [false, true] {
        let dir = TempDir::new().expect("dir");
        let (mut a, mut b, r) = pair(&dir, default);
        let unconnected = b.snapshot(&a);
        let direct =
            a.h.test_peer_selection(&r, unconnected.clone())
                .expect("direct");
        assert!(matches!(direct, Submission::Direct(_)));
        assert!(b.h.accepts_submission(&direct, &r));
        let offer = a.decide(&b, PeerDecision::Offer);
        assert!(a.h.test_peer_selection(&r, b.snapshot(&a)).is_none());
        b.decide(&a, PeerDecision::Accept(offer.generation));
        let mut matched = b.snapshot(&a);
        let connected =
            a.h.test_peer_selection(&r, matched.clone())
                .expect("connected");
        assert!(b.h.accepts_submission(&connected, &r));
        // The same assignment and live identities cannot rescue a stale grant.
        let Submission::Connected(mut stale) = connected.clone() else {
            panic!("expected connected")
        };
        stale.destination.local.generation = ObservationId::random();
        assert!(!b.h.accepts_submission(&Submission::Connected(stale), &r));
        // A mismatched snapshot cannot use an otherwise valid worker landing.
        matched.consent.as_mut().expect("grant").accepted = Some(ObservationId::random());
        matched.worker_selection = unconnected.worker_selection;
        assert!(a.h.test_peer_selection(&r, matched).is_none());
        b.decide(&a, PeerDecision::Revoke);
        assert!(!b.h.accepts_submission(&connected, &r));
        a.h.shutdown().expect("shutdown");
        b.h.shutdown().expect("shutdown");
    }
}

#[test]
fn direct_worker_callback_rechecks_sender_offer() {
    let dir = TempDir::new().expect("dir");
    let (mut a, mut b, r) = pair(&dir, false);
    let selection = a.h.test_peer_selection(&r, b.snapshot(&a)).expect("direct");
    let Submission::Direct(pin) = selection.clone() else {
        panic!("expected direct")
    };
    let (client, request) = install_callback(
        &mut a,
        r,
        selection,
        pin.worker.as_ref().expect("worker").incarnation,
    );
    let callback = DirectPeerRequest { pin, request };
    assert!(
        a.h.direct_peer_callback(&client, callback.clone())
            .authorized
    );
    a.decide(&b, PeerDecision::Offer);
    assert!(!a.h.direct_peer_callback(&client, callback).authorized);
    a.h.shutdown().expect("shutdown");
    b.h.shutdown().expect("shutdown");
}

/// A publication already parked at the head of the queue can hold both
/// the local decision and the later authenticated receive behind it.
#[test]
fn receiver_offer_fences_direct_worker_ingress_and_deferred_receive() {
    let dir = TempDir::new().expect("dir");
    let (mut a, mut b, r) = pair(&dir, false);
    let before = b.snapshot(&a);
    let direct = a.h.test_peer_selection(&r, before.clone()).expect("direct");
    assert!(b.h.accepts_submission(&direct, &r));
    let peer = crate::test_connection_id("worker-peer");
    let sink = connect_test_client(&mut b.h, "worker-peer", tau_proto::ClientKind::External);
    b.h.peer_messaging
        .external_message_peers
        .insert(peer.clone());
    b.h.peer_messaging
        .external_message_peer_versions
        .insert(peer.clone(), tau_proto::PROTOCOL_VERSION);

    super::peer_consent::connect(
        &mut b.h,
        &b.owner.main.agent,
        serde_json::json!({"operation":"offer","peer":"&side-a"}),
    );
    let Some(Pending::Lookup(_, _, id, _)) = b.h.peer_messaging.consent_controls.first() else {
        panic!("offer lookup")
    };
    let id = *id;
    park_peer_publications(&mut b.h);
    // Supply the lookup response before pumping any socket completions.
    b.h.peer_consent_observed(
        id,
        Ok(PeerConsentSnapshot {
            request: id,
            endpoint: Some(a.owner.clone()),
            consent: None,
            member: None,
            selection: None,
            worker_selection: None,
        }),
    );
    assert!(matches!(
        b.h.peer_messaging.consent_controls.first(),
        Some(Pending::Publication(..))
    ));
    assert!(
        b.h.finish_connected_peer_auth(
            peer.clone(),
            b.h.session_runtime.current_session_generation,
            r.clone(),
            Some(Box::new(direct.clone())),
            Ok(()),
            Instant::now()
        )
        .is_none()
    );
    assert!(b.h.peer_intents().is_empty());
    assert!(
        b.h.peer_messaging
            .pending_external_receive_acks
            .contains_key(&r.message_id)
    );

    b.h.handle_extension_event(
        "gate",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("unpark");
    let after = b.snapshot(&a);
    assert!(after.consent.is_some());
    assert!(after.worker_selection.is_none());
    assert!(b.h.peer_messaging.pending_external_receive_acks.is_empty());
    let rejected = sink.lock().expect("sink").iter().any(|frame| {
        matches!(&frame.frame, HarnessOutputMessage::ExternalAgentMessageResult(result)
            if result.request_id == r.request_id && result.failure.is_some())
    });
    assert!(rejected);
    let history =
        b.h.session_runtime
            .agent_store
            .snapshot_agent_events_for_test(b.worker.agent.as_str())
            .expect("history");
    assert!(!history.iter().any(|entry| {
        matches!(&entry.event, Event::AgentMessageReceived(m) if m.message_id == r.message_id)
    }));

    // Even a peer returning a stale selection alongside consent cannot
    // induce a direct submission. An already selected body fails at ingress.
    assert!(
        a.h.test_peer_selection(
            &r,
            PeerConsentSnapshot {
                worker_selection: before.worker_selection,
                ..after
            }
        )
        .is_none()
    );
    assert!(!b.h.accepts_submission(&direct, &r));
    assert!(
        b.h.start_peer_auth(peer, r, direct, Instant::now())
            .expect("ingress rejection")
            .failure
            .is_some()
    );
    a.h.shutdown().expect("shutdown");
    b.h.shutdown().expect("shutdown");
}

/// Hold local mutations behind one unrelated publication until the gate passes.
pub(super) fn park_peer_publications(h: &mut Harness) {
    let gate = connect_test_tool(h, "gate");
    h.handle_extension_event(
        "gate",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(tau_proto::EventName::UI_PROMPT_DRAFT)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("interceptor");
    h.publish_event(
        None,
        Event::UiPromptDraft(UiPromptDraft {
            session_id: h.session_runtime.current_session_id.clone(),
            target_agent_id: None,
            text: Some("park".into()),
        }),
    );
    assert!(matches!(
        intercepted_payload(&gate).0,
        Event::UiPromptDraft(_)
    ));
}

fn install_callback(
    a: &mut Side,
    r: ExternalAgentMessageRequest,
    selection: Submission,
    sender_incarnation: u64,
) -> (tau_proto::ConnectionId, ExternalAgentMessageAuthRequest) {
    let client = crate::test_connection_id("worker-peer");
    a.h.peer_messaging
        .external_message_peer_versions
        .insert(client.clone(), tau_proto::PROTOCOL_VERSION);
    let call = ToolCallId::new("worker-send");
    a.h.tool_routing
        .tool_runtime
        .tool_agents
        .insert(call.clone(), r.sender_id.clone());
    a.h.peer_messaging.pending_external_message_auth.insert(
        r.message_id.clone(),
        PendingExternalAgentMessageAuth {
            pin: Some(Box::new(ActivePeerSend {
                sender_incarnation,
                selection,
                conversation: r.sender_id.clone(),
                call,
                generation: a.h.session_runtime.current_session_generation,
                release: None,
            })),
            delivery_delay: r.delivery_delay,
            capability: r.capability.clone(),
            sender_session_id: r.sender_session_id.clone(),
            sender_id: r.sender_id.clone(),
            recipient_session_id: r.recipient_session_id.clone(),
            recipient: r.recipient.clone(),
            kind: r.kind,
            sender_notice: r.sender_notice.clone(),
            message: r.message.clone(),
        },
    );
    (
        client,
        ExternalAgentMessageAuthRequest {
            request_id: r.request_id,
            message_id: r.message_id,
            delivery_delay: r.delivery_delay,
            capability: r.capability,
            sender_session_id: r.sender_session_id,
            sender_id: r.sender_id,
            recipient_session_id: r.recipient_session_id,
            recipient: r.recipient,
            kind: r.kind,
            sender_notice: r.sender_notice,
            message: r.message,
        },
    )
}

// Local confirmation cut only: model reload by changing the live generation
// without altering the durable actor. Each transition starts with a freshly
// authorized send and changes exactly one side of its frozen evidence.
#[test]
fn bounded_worker_confirmation() {
    use tau_proto::peer_lane::ConnectedPeerRequest;
    #[derive(Clone, Copy, Debug)]
    enum Change {
        Main,
        Worker,
        Assignment,
        Consent,
    }
    for default in [false, true] {
        for sender in [false, true] {
            let dir = TempDir::new().expect("dir");
            let (mut a, mut b, r) = pair(&dir, default);
            let offer = a.decide(&b, PeerDecision::Offer);
            b.decide(&a, PeerDecision::Accept(offer.generation));
            assert_eq!(
                b.h.peer_sender(
                    &b.worker.agent,
                    &a.owner.session,
                    &Recipient::Exact(a.worker.agent.clone())
                )
                .is_some(),
                !default
            );
            for change in [
                Change::Main,
                Change::Worker,
                Change::Assignment,
                Change::Consent,
            ] {
                let selection =
                    a.h.test_peer_selection(&r, b.snapshot(&a))
                        .expect("connected worker selection");
                let Submission::Connected(pin) = selection.clone() else {
                    panic!("connected")
                };
                let (client, request) =
                    install_callback(&mut a, r.clone(), selection.clone(), pin.incarnation);
                let callback = ConnectedPeerRequest { pin, request };
                assert!(
                    a.h.connected_peer_callback(&client, callback.clone())
                        .authorized
                );
                assert!(b.h.accepts_submission(&selection, &r));

                let (side, other) = if sender { (&mut a, &b) } else { (&mut b, &a) };
                match change {
                    Change::Main | Change::Worker => {
                        let id = if matches!(change, Change::Main) {
                            &side.owner.main.agent
                        } else {
                            &side.worker.agent
                        };
                        side.h
                            .agent_runtime
                            .agent_registry
                            .agents
                            .get_mut(id)
                            .expect("live actor")
                            .identity
                            .runtime_incarnation += 1;
                    }
                    Change::Assignment => {
                        let lane = side.h.peer_lanes()[0].clone();
                        side.commit(Event::SessionPeerLaneChanged(Box::new(
                            SessionPeerLaneChanged::Clear(lane),
                        )));
                        side.assign(other, !sender && default);
                    }
                    Change::Consent => {
                        side.decide(other, PeerDecision::Revoke);
                    }
                }
                let confirmed = a.h.connected_peer_callback(&client, callback).authorized;
                let accepted = b.h.accepts_submission(&selection, &r);
                // Neither local check observes changes at the other end.
                assert_eq!(
                    (confirmed, accepted),
                    (!sender, sender),
                    "default={default} sender={sender} {change:?}"
                );
            }
            a.h.shutdown().expect("shutdown");
            b.h.shutdown().expect("shutdown");
        }
    }
}

// A stale exact source still hides an otherwise live default route.
// Compare unconnected and matched-grant lookups at the same identity cut.
#[test]
fn bounded_worker_shadowing() {
    for stale in [false, true] {
        let dir = TempDir::new().expect("dir");
        let (mut a, mut b, _) = pair(&dir, true);
        assert!(b.h.worker_landing(&a.owner, &a.worker).is_some());
        b.assign(&a, false);
        let mut actor = a.worker.clone();
        if stale {
            actor.creation = ObservationId::random();
        }
        assert_eq!(b.h.worker_landing(&a.owner, &actor).is_some(), !stale);
        let offer = a.decide(&b, PeerDecision::Offer);
        b.decide(&a, PeerDecision::Accept(offer.generation));
        let grant = a.h.current_peer_consent(&b.owner.session).expect("grant");
        assert_eq!(b.h.select_peer_lane(grant, &actor).is_some(), !stale);
        a.h.shutdown().expect("shutdown");
        b.h.shutdown().expect("shutdown");
    }
}
