//! Two independent foreground daemons, sharing only private socket discovery.

use std::path::Path;

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde_json::{Value, json};
use tau_e2e_tests::DurableSessionSnapshot;
use tau_proto::{
    AgentMessageReceived, AgentStarted, ExternalAgentMessageFailure, ExternalAgentMessageRecipient,
    ExternalAgentMessageRequest, HarnessOutputMessage, PeerMessageReview, PeerMessageReviewAllow,
    PeerMessageReviewReference, SessionAgentLoaded, SessionId, ToolCallId,
};
use tau_socket::SocketReceive;

use super::*;

const SESSION_A: &str = "peer-cutover-a";
const SESSION_B: &str = "peer-cutover-b";
const MAIN_A: &str = "fixture-main-a";
const MAIN_B: &str = "fixture-main-b";
const WORKER_A: &str = "fixture-worker-a";
const WORKER_B: &str = "fixture-worker-b";
const OTHER_B: &str = "fixture-other-b";
const INBOUND: &str = "immutable legacy inbound body";
const OUTBOUND: &str = "immutable legacy outbound body";
const DIRECT_REPLY: &str = "direct reply before offer";
const BLOCKED_WORKER: &str = "worker send with local offer only";
const BLOCKED_REPLY: &str = "worker reply with remote offer only";
const CONNECTED_REPLY: &str = "worker reply after acceptance";
const FIRST_WORKER: &str = "first message on the reciprocal worker route";
const ONE_SIDED: &str = "one-sided offer cannot authorize this send";
const REVERSE_REVOKED: &str = "reverse send after the peer revoked";
const WORKER_BODY: &str = "body addressed to authenticated worker lane";
const SEPARATE_MAIN_BODY: &str = "main send cannot borrow the worker's receive route";
const REPLAY_BODY: &str = "body sent again explicitly after cold restart";
const MIXED_REPLY: &str = "reply from a worker with a historical assignment";
const OLD_RPC: &str = "legacy-wire-cutover-fixture";
const PULL_ONLY: Duration = Duration::MAX;

type Error = Box<dyn std::error::Error>;

/// First authenticated contact succeeds immediately at a fresh headless
/// receiver, with no receiver UI, retries or pre-existing membership.
#[test]
fn deterministic_serve_main_accepts_authenticated_peer_at_ready() -> Result<(), Error> {
    const BODY: &str = "first authenticated message after serve readiness";
    let mut actions = Vec::new();
    peer(
        &mut actions,
        "send",
        "message",
        send_args(format!("&{SESSION_B}"), BODY),
        false,
    );
    let left = fixture(
        SESSION_A,
        ScenarioV2::new(
            "serve-main-sender",
            vec![ScenarioLaneV2 {
                ctx_id: "main".to_owned(),
                actions,
            }],
        ),
    )?;
    seed(
        &left,
        SESSION_A,
        MAIN_A,
        &[],
        legacy_outbound(MAIN_B, OUTBOUND)?,
    )?;
    let right = fixture(
        SESSION_B,
        ScenarioV2::new(
            "serve-main-receiver",
            vec![ScenarioLaneV2 {
                ctx_id: "unexpected".to_owned(),
                actions: vec![ScenarioActionV2::Text {
                    user_text: "no prompt should arrive".to_owned(),
                    response: "unexpected inference".to_owned(),
                }],
            }],
        ),
    )?;
    let config_path = right.config_dir().join("harness.yaml");
    defer_message_wakes(&right)?;

    let mut sender = launch(&left, left.runtime_dir(), SESSION_A)?;
    let mut command = cli(&right);
    command
        .env("XDG_RUNTIME_DIR", left.runtime_dir())
        .env("TAU_HARNESS_STATE_DIR", right.harness_state_dir())
        .env("TAU_HARNESS_CONFIG_FILE", &config_path);
    let receiver = spawn_serve(
        &right,
        &socket_path(left.runtime_dir(), SESSION_B),
        SESSION_B,
        command,
    )?;
    assert_eq!(
        right.trace()?.trim(),
        "scenario=serve-main-receiver configured"
    );
    drive(&mut sender, MAIN_A, "send")?;
    kill(Pid::from_raw(receiver.pid().try_into()?), Signal::SIGTERM)?;
    receiver.finish()?;
    sender.stop()?;
    left.assert_consumed()?;

    let received = snapshot(&right, SESSION_B)?;
    let main = received
        .session_events
        .iter()
        .find_map(|record| match &record.event {
            Event::SessionAgentLoaded(loaded) if loaded.main => Some(&loaded.agent_id),
            _ => None,
        })
        .expect("fresh receiver bound a main");
    assert_receipts(&received, BODY, MAIN_A, main.as_str(), None)?;
    let [receipt] = receives(&received, BODY)
        .try_into()
        .expect("exactly one receipt");
    assert_peer_address(&snapshot(&left, SESSION_A)?, receipt, None)?;
    assert_eq!(
        right.trace()?.trim(),
        "scenario=serve-main-receiver configured"
    );
    right.acknowledge_expected_failure();
    Ok(())
}

/// A single local rule delegates the existing conversation in both directions.
#[test]
fn deterministic_direct_main_delegates_and_replaces_without_connecting() -> Result<(), Error> {
    let mut alice = Vec::new();
    for (label, destination, rejected) in [
        ("bare", format!("&{SESSION_B}"), false),
        ("explicit", address(SESSION_B, MAIN_B), false),
        ("conflict", address(SESSION_B, OTHER_B), true),
        ("replacement", address(SESSION_B, MAIN_B), false),
        ("cleared", format!("&{SESSION_B}"), false),
    ] {
        peer(
            &mut alice,
            label,
            "message",
            send_args(destination, label),
            rejected,
        );
    }
    let mut main = Vec::new();
    for (label, target) in [("delegate", WORKER_B), ("replace", OTHER_B)] {
        peer(
            &mut main,
            label,
            "route",
            json!({"operation":"assign","source":address(SESSION_A, MAIN_A),"target":target,"purpose":"Investigate a build failure"}),
            false,
        );
    }
    append_peer(
        &mut main,
        "clear",
        "route",
        json!({"operation":"clear"}),
        false,
        Some(ToolCallId::new("replace")),
    );
    let mut worker = Vec::new();
    for (label, destination, rejected) in [
        ("before", format!("&{SESSION_A}"), true),
        ("reply", address(SESSION_A, MAIN_A), false),
        ("bare-reply", format!("&{SESSION_A}"), false),
        ("after", address(SESSION_A, MAIN_A), true),
    ] {
        peer(
            &mut worker,
            label,
            "message",
            send_args(destination, label),
            rejected,
        );
    }
    let lane = |id: &str, actions| ScenarioLaneV2 {
        ctx_id: id.into(),
        actions,
    };
    let a = fixture(
        SESSION_A,
        ScenarioV2::new("main", vec![lane("main", alice)]),
    )?;
    let b = fixture(
        SESSION_B,
        ScenarioV2::new("delegate", vec![lane("main", main), lane("worker", worker)]),
    )?;
    defer_message_wakes(&a)?;
    defer_message_wakes(&b)?;
    seed(
        &a,
        SESSION_A,
        MAIN_A,
        &[],
        legacy_outbound(OTHER_B, OUTBOUND)?,
    )?;
    seed(
        &b,
        SESSION_B,
        MAIN_B,
        &[WORKER_B, OTHER_B],
        legacy_inbound()?,
    )?;
    let mut left = launch(&a, a.runtime_dir(), SESSION_A)?;
    let mut right = launch(&b, a.runtime_dir(), SESSION_B)?;
    drive(&mut right, WORKER_B, "before")?;
    drive(&mut right, MAIN_B, "delegate")?;
    for label in ["bare", "explicit", "conflict"] {
        drive(&mut left, MAIN_A, label)?;
    }
    for label in ["reply", "bare-reply"] {
        drive(&mut right, WORKER_B, label)?;
    }
    drive(&mut right, MAIN_B, "replace")?;
    drive(&mut right, WORKER_B, "after")?;
    drive(&mut left, MAIN_A, "replacement")?;
    drive(&mut right, MAIN_B, "clear")?;
    drive(&mut left, MAIN_A, "cleared")?;
    left.stop()?;
    right.stop()?;
    a.assert_consumed()?;
    b.assert_consumed()?;
    let a = snapshot(&a, SESSION_A)?;
    let b = snapshot(&b, SESSION_B)?;
    for (label, target) in [
        ("bare", WORKER_B),
        ("explicit", WORKER_B),
        ("replacement", OTHER_B),
        ("cleared", MAIN_B),
    ] {
        assert_receipts(&b, label, MAIN_A, target, None)?;
        let received = receives(&b, label);
        assert_eq!(received.len(), 1);
        let exact = matches!(label, "explicit" | "replacement").then_some(MAIN_B);
        assert_peer_address(&a, received[0], exact)?;
        assert_eq!(received[0].intended_recipient.as_deref(), exact);
        assert_tool_landing(&a, label, target, &received[0].message_id)?;
    }
    for label in ["reply", "bare-reply"] {
        assert_receipts(&a, label, WORKER_B, MAIN_A, None)?;
        assert_eq!(sent_count(&b, label), 1);
    }
    assert!(receives(&b, "conflict").is_empty());
    for label in ["before", "after"] {
        assert!(receives(&a, label).is_empty());
    }
    Ok(())
}

/// An exact address first reaches main, both before and after bilateral
/// consent. A matching receive route handles only fresh sends.
#[test]
fn deterministic_peer_first_contact_wakes_main_and_preserves_worker_routing() -> Result<(), Error> {
    const FIRST: &str = "first message intended for Bob";
    const CONNECTED: &str = "connected message intended for Bob";
    const MISMATCH: &str = "another worker cannot bypass the assigned route";
    const FRESH: &str = "fresh message on the assigned route to Bob";
    let bare = |session: &str| format!("&{session}");
    let mut alice = Vec::new();
    peer(
        &mut alice,
        "greet",
        "message",
        send_args(address(SESSION_B, WORKER_B), FIRST),
        false,
    );
    peer(
        &mut alice,
        "inspect",
        "session_connect",
        json!({"operation":"inspect","peer":bare(SESSION_B)}),
        false,
    );
    peer(
        &mut alice,
        "offer",
        "session_connect",
        json!({"operation":"offer","peer":bare(SESSION_B)}),
        false,
    );
    peer(
        &mut alice,
        "greet-connected",
        "message",
        send_args(address(SESSION_B, WORKER_B), CONNECTED),
        false,
    );
    peer(
        &mut alice,
        "mismatch",
        "message",
        send_args(address(SESSION_B, OTHER_B), MISMATCH),
        true,
    );
    peer(
        &mut alice,
        "follow-route",
        "message",
        send_args(address(SESSION_B, MAIN_B), FRESH),
        false,
    );
    let mut bob = Vec::new();
    append_peer(
        &mut alice,
        "revoke",
        "session_connect",
        json!({"operation":"revoke","peer":bare(SESSION_B)}),
        false,
        Some(ToolCallId::new("offer")),
    );
    peer(
        &mut alice,
        "fresh-greeting",
        "message",
        send_args(bare(SESSION_B), "hello again"),
        false,
    );
    release(&mut bob, "release-local", Some(review_ref(MAIN_B)?), false);
    // No new UI submission: the preceding human task remains release-local.
    direct_message_turn(
        &mut bob,
        "release-local",
        "answer",
        send_args(address(SESSION_A, MAIN_A), "hello A"),
    );
    peer(
        &mut bob,
        "unmatched-offer",
        "message",
        send_args(address(SESSION_A, MAIN_A), "blocked by unmatched offer"),
        true,
    );
    peer(
        &mut bob,
        "accept",
        "session_connect",
        json!({"operation":"accept","peer":bare(SESSION_A)}),
        false,
    );
    bob.push(ScenarioActionV2::Text {
        user_text: "accept".into(),
        response: "I received the connected greeting.".into(),
    });
    peer(
        &mut bob,
        "route",
        "route",
        json!({"operation":"assign","purpose":"Triage incoming reports","source":address(SESSION_A,MAIN_A),"target":WORKER_B}),
        false,
    );
    peer(
        &mut bob,
        "local-generation",
        "session_connect",
        json!({"operation":"offer","peer":bare(SESSION_A)}),
        false,
    );
    append_peer(
        &mut bob,
        "revoke",
        "session_connect",
        json!({"operation":"revoke","peer":bare(SESSION_A)}),
        false,
        Some(ToolCallId::new("local-generation")),
    );
    bob.push(ScenarioActionV2::Text {
        user_text: "revoke".into(),
        response: "I received the new greeting.".into(),
    });
    let scenario = |name: &str, actions| {
        ScenarioV2::new(
            name,
            vec![ScenarioLaneV2 {
                ctx_id: "main".into(),
                actions,
            }],
        )
    };
    let a = fixture(SESSION_A, scenario("direct-a", alice))?;
    defer_message_wakes(&a)?;
    let b = fixture(
        SESSION_B,
        ScenarioV2::new(
            "direct-b",
            vec![
                ScenarioLaneV2 {
                    ctx_id: "main".into(),
                    actions: bob,
                },
                ScenarioLaneV2 {
                    ctx_id: "worker".into(),
                    actions: vec![
                        ScenarioActionV2::Text {
                            user_text: "prepare worker".into(),
                            response: "Ready.".into(),
                        },
                        route_wake("route-added"),
                        ScenarioActionV2::Text {
                            user_text: "prepare worker".into(),
                            response: "I received the fresh followup.".into(),
                        },
                        route_wake("route-removed"),
                    ],
                },
            ],
        ),
    )?;
    seed(
        &a,
        SESSION_A,
        MAIN_A,
        &[],
        legacy_outbound(OTHER_B, OUTBOUND)?,
    )?;
    seed(&b, SESSION_B, MAIN_B, &[WORKER_B], legacy_inbound()?)?;
    let mut first_a = launch(&a, a.runtime_dir(), SESSION_A)?;
    let mut first_b = launch(&b, a.runtime_dir(), SESSION_B)?;
    drive(&mut first_b, MAIN_B, "release-local")?;
    drive(&mut first_b, WORKER_B, "prepare worker")?;
    drive(&mut first_a, MAIN_A, "greet")?;
    wait_for_turn(&mut first_b.ui, MAIN_B.parse()?, None, FIRST)?;
    drive(&mut first_a, MAIN_A, "inspect")?;
    drive(&mut first_a, MAIN_A, "offer")?;
    drive(&mut first_b, MAIN_B, "unmatched-offer")?;
    drive(&mut first_b, MAIN_B, "accept")?;
    drive(&mut first_a, MAIN_A, "greet-connected")?;
    wait_for_turn(&mut first_b.ui, MAIN_B.parse()?, None, CONNECTED)?;
    let mut worker_observer = observe_worker(a.runtime_dir(), &first_b.session)?;
    drive(&mut first_b, MAIN_B, "route")?;
    wait_for_turn(&mut worker_observer, WORKER_B.parse()?, None, "I assigned")?;
    drive(&mut first_a, MAIN_A, "mismatch")?;
    drive(&mut first_a, MAIN_A, "follow-route")?;
    wait_for_turn(&mut worker_observer, WORKER_B.parse()?, None, FRESH)?;
    drive(&mut first_b, MAIN_B, "local-generation")?;
    drive(&mut first_a, MAIN_A, "revoke")?;
    drive(&mut first_b, MAIN_B, "revoke")?;
    wait_for_turn(
        &mut worker_observer,
        WORKER_B.parse()?,
        None,
        "I removed your assignment",
    )?;
    drive(&mut first_a, MAIN_A, "fresh-greeting")?;
    wait_for_turn(&mut first_b.ui, MAIN_B.parse()?, None, "hello again")?;
    first_a.stop()?;
    first_b.stop()?;
    a.assert_consumed()?;
    b.assert_consumed()?;
    let a = snapshot(&a, SESSION_A)?;
    let b = snapshot(&b, SESSION_B)?;
    for (call, body) in [("greet", FIRST), ("greet-connected", CONNECTED)] {
        assert_main_landing(&a, &b, call, body)?;
    }
    assert_receipts(&b, "hello again", MAIN_A, MAIN_B, None)?;
    assert_eq!(receives(&b, "hello again").len(), 1);
    assert!(receives(&b, MISMATCH).is_empty());
    assert_eq!(sent_count(&a, MISMATCH), 0);
    assert!(receives(&a, "blocked by unmatched offer").is_empty());
    assert_eq!(sent_count(&b, "blocked by unmatched offer"), 0);
    assert_receipts(&a, "hello A", MAIN_B, MAIN_A, None)?;
    assert_eq!(sent_count(&b, "hello A"), 1);
    for side in ["local", "remote"] {
        assert_eq!(
            tau_proto::cbor_field(tool_result(&a, MAIN_A, "inspect")?, side),
            Some(&CborValue::Null)
        );
    }
    assert_receipts(&b, FRESH, MAIN_A, WORKER_B, None)?;
    let routed = receives(&b, FRESH);
    assert_eq!(routed.len(), 1);
    assert_eq!(
        routed[0].intended_recipient.as_ref().map(AgentId::as_str),
        Some(MAIN_B)
    );
    assert_eq!(sent_count(&a, FRESH), 1);
    assert_tool_landing(&a, "follow-route", WORKER_B, &routed[0].message_id)?;
    Ok(())
}

fn direct_message_turn(
    actions: &mut Vec<ScenarioActionV2>,
    latest_user: &str,
    call: &str,
    arguments: Value,
) {
    let call_id = ToolCallId::new(call);
    actions.extend([
        ScenarioActionV2::PeerTool {
            user_text: latest_user.into(),
            call_id: call_id.clone(),
            tool: "message".into(),
            arguments,
            generation_from_offer: None,
        },
        ScenarioActionV2::PeerToolResult {
            call_id,
            rejected: false,
        },
    ]);
}

/// Consent, exact worker authority, cold boot and immutable reviews traverse
/// the real socket, provider, native tools and journals.
#[test]
fn deterministic_peer_cutover_uses_bilateral_authenticated_lanes() -> Result<(), Error> {
    let a = fixture(SESSION_A, scenarios_a()?)?;
    let b = fixture(SESSION_B, scenarios_b()?)?;
    defer_message_wakes(&b)?;
    let runtime = a.runtime_dir();
    seed(
        &a,
        SESSION_A,
        MAIN_A,
        &[WORKER_A],
        legacy_outbound(OTHER_B, OUTBOUND)?,
    )?;
    seed(
        &b,
        SESSION_B,
        MAIN_B,
        &[WORKER_B, OTHER_B],
        legacy_inbound()?,
    )?;

    let mut first_a = launch(&a, runtime, SESSION_A)?;
    let mut first_b = launch(&b, runtime, SESSION_B)?;
    old_rpc_rejected(runtime, &MAIN_A.parse()?, &MAIN_B.parse()?)?;

    drive(&mut first_b, MAIN_B, "release-local")?;
    drive(&mut first_a, WORKER_A, "prepare worker")?;
    let mut worker_observer = observe_worker(runtime, &first_a.session)?;
    drive(&mut first_a, MAIN_A, "assign-local-worker")?;
    wait_for_turn(&mut worker_observer, WORKER_A.parse()?, None, "I assigned")?;
    drop(worker_observer);
    drive(&mut first_a, WORKER_A, "missing-reciprocal")?;
    drive(&mut first_b, MAIN_B, "assign-local-worker")?;
    drive(&mut first_a, WORKER_A, "first-worker-send")?;
    drive(&mut first_b, WORKER_B, "direct-reply")?;
    wait_for_turn(&mut first_a.ui, WORKER_A.parse()?, None, DIRECT_REPLY)?;
    drive(&mut first_a, MAIN_A, "offer")?;
    drive(&mut first_a, WORKER_A, "blocked-worker")?;
    drive(&mut first_b, WORKER_B, "blocked-reply")?;
    drive(&mut first_a, MAIN_A, "retry-offer")?;
    drive(&mut first_a, MAIN_A, "inspect-one-sided")?;
    drive(&mut first_a, MAIN_A, "send-one-sided")?;
    drive(&mut first_b, MAIN_B, "accept")?;
    drive(&mut first_a, MAIN_A, "main-cannot-borrow-worker-route")?;
    // Consume the main-addressed input before the restart recovery cut.
    drive(&mut first_b, MAIN_B, "retry-accept")?;
    drive(&mut first_a, WORKER_A, "send-worker-lane")?;
    drive(&mut first_b, WORKER_B, "connected-reply")?;
    wait_for_turn(&mut first_a.ui, WORKER_A.parse()?, None, CONNECTED_REPLY)?;
    drive(&mut first_a, MAIN_A, "deny-retargeting-legacy-hold")?;
    drive(&mut first_b, WORKER_B, "read worker inbox")?;
    first_b.stop()?;
    first_a.stop()?;
    defer_message_wakes(&a)?;
    let a_before = snapshot(&a, SESSION_A)?;
    let b_before = snapshot(&b, SESSION_B)?;
    assert_fallback(
        &a_before,
        &b_before,
        "missing-reciprocal",
        "one worker route only",
    )?;
    assert!(receives(&b_before, ONE_SIDED).is_empty());
    for body in [BLOCKED_WORKER, BLOCKED_REPLY] {
        for snapshot in [&a_before, &b_before] {
            assert!(receives(snapshot, body).is_empty());
            assert_eq!(sent_count(snapshot, body), 0);
        }
    }
    for body in [DIRECT_REPLY, CONNECTED_REPLY] {
        assert_eq!(sent_count(&b_before, body), 1);
        assert_eq!(receives(&a_before, body).len(), 1);
        assert_receipts(&a_before, body, WORKER_B, WORKER_A, None)?;
    }
    assert_eq!(sent_count(&a_before, WORKER_BODY), 1);
    assert_eq!(sent_count(&a_before, FIRST_WORKER), 1);
    assert!(receives(&a_before, FIRST_WORKER).is_empty());
    assert_eq!(receives(&b_before, FIRST_WORKER).len(), 1);
    assert_receipts(&b_before, FIRST_WORKER, WORKER_A, WORKER_B, None)?;
    assert_eq!(
        tool_result(&a_before, MAIN_A, "offer")?,
        tool_result(&a_before, MAIN_A, "retry-offer")?,
    );
    assert_eq!(
        tool_result(&b_before, MAIN_B, "accept")?,
        tool_result(&b_before, MAIN_B, "retry-accept")?,
    );
    let one_sided = tool_result(&a_before, MAIN_A, "inspect-one-sided")?;
    assert_eq!(
        tau_proto::cbor_field(one_sided, "connected"),
        Some(&CborValue::Bool(false)),
    );
    assert_receipts(&b_before, WORKER_BODY, WORKER_A, WORKER_B, None)?;
    assert_receipts(
        &b_before,
        INBOUND,
        MAIN_A,
        WORKER_B,
        Some(PeerMessageReview::Released {
            source: review_ref(MAIN_B)?,
        }),
    )?;
    let inbound_source = receives(&b_before, INBOUND)
        .into_iter()
        .find(|received| received.recipient_id.as_str() == MAIN_B)
        .ok_or("missing intact original inbound review")?;
    let inbound_copy = receives(&b_before, INBOUND)
        .into_iter()
        .find(|received| received.recipient_id.as_str() == WORKER_B)
        .ok_or("missing locally released review")?;
    assert_eq!(inbound_copy.message_id, inbound_source.message_id);
    assert_eq!(inbound_copy.message, inbound_source.message);
    assert_eq!(
        inbound_copy.sender_session_id,
        inbound_source.sender_session_id
    );
    assert!(receives(&b_before, OUTBOUND).is_empty());
    assert!(receives(&b_before, OLD_RPC).is_empty());
    assert_main_landing(
        &a_before,
        &b_before,
        "main-cannot-borrow-worker-route",
        SEPARATE_MAIN_BODY,
    )?;

    // Model an upgraded installation where only A's route has been renewed.
    // B's original lane still depends on these exact two consent generations.
    {
        use tau_proto::peer_lane::{PeerLaneAuthority, SessionPeerLaneChanged};
        let mut store =
            tau_core::SessionStore::open_fixture(b.harness_state_dir().join("sessions"))?;
        let membership = store.session(SESSION_B).ok_or("missing session B")?;
        let consent = &membership.peer_consents()[0];
        let mut historical = membership.peer_lanes()[0].clone();
        historical.authority = PeerLaneAuthority::Connected {
            source: historical.source().expect("grant").clone(),
            local_grant: consent.local.generation,
            remote_grant: consent.accepted.ok_or("missing acceptance")?,
        };
        historical.assignment.purpose = None;
        historical.assignment.generation = tau_proto::ObservationId::random();
        store.append_session_event(
            SESSION_B,
            None,
            Event::SessionPeerLaneChanged(Box::new(SessionPeerLaneChanged::Assign(historical))),
        )?;
    }
    let mut second_a = launch(&a, runtime, SESSION_A)?;
    let mut second_b = launch(&b, runtime, SESSION_B)?;
    drive(&mut second_a, MAIN_A, "inspect-bilateral")?;
    drive(&mut second_a, WORKER_A, "send-after-cold-boot")?;
    drive(&mut second_b, WORKER_B, "reply-after-cold-boot")?;
    // Revoke proves that a persisted local generation is actionable even when
    // the target is offline. Restart B before checking the independent view.
    second_b.stop()?;
    drive(&mut second_a, MAIN_A, "revoke")?;
    let mut third_b = launch(&b, runtime, SESSION_B)?;
    drive(&mut third_b, MAIN_B, "inspect-revoked")?;
    drive(&mut third_b, MAIN_B, "send-after-peer-revocation")?;
    drive(&mut second_a, WORKER_A, "send-after-revocation")?;
    second_a.stop()?;
    third_b.stop()?;

    let a_after = snapshot(&a, SESSION_A)?;
    let b_after = snapshot(&b, SESSION_B)?;
    assert_eq!(
        tau_proto::cbor_field(
            tool_result(&a_after, MAIN_A, "inspect-bilateral")?,
            "connected"
        ),
        Some(&CborValue::Bool(true)),
    );
    assert_eq!(
        tau_proto::cbor_field(
            tool_result(&b_after, MAIN_B, "inspect-revoked")?,
            "connected"
        ),
        Some(&CborValue::Bool(false)),
    );
    assert_eq!(receives(&b_after, INBOUND), receives(&b_before, INBOUND));
    assert_eq!(
        receives(&a_after, FIRST_WORKER),
        receives(&a_before, FIRST_WORKER)
    );
    assert_eq!(
        receives(&b_after, FIRST_WORKER),
        receives(&b_before, FIRST_WORKER)
    );
    assert_eq!(
        receives(&b_after, WORKER_BODY),
        receives(&b_before, WORKER_BODY)
    );
    assert_receipts(&b_after, REPLAY_BODY, WORKER_A, WORKER_B, None)?;
    assert_receipts(&a_after, MIXED_REPLY, WORKER_B, WORKER_A, None)?;
    assert!(receives(&b_after, OUTBOUND).is_empty());
    assert!(receives(&b_after, "revoked worker lane").is_empty());
    assert!(receives(&a_after, REVERSE_REVOKED).is_empty());
    assert_eq!(sent_count(&b_after, REVERSE_REVOKED), 0);
    assert_eq!(receives(&a_after, OUTBOUND), receives(&a_before, OUTBOUND));
    assert_eq!(
        sent_count(&a_after, WORKER_BODY),
        sent_count(&a_before, WORKER_BODY)
    );
    assert_eq!(sent_count(&a_after, OUTBOUND), 0);
    a.assert_consumed()?;
    b.assert_consumed()?;
    Ok(())
}

/// Live per-daemon process and its exact-session UI connection.
struct Live {
    /// Real foreground Tau process, with bounded group cleanup.
    daemon: DaemonGuard,
    /// Exact session claim for authenticated UI prompts.
    session: SessionId,
    /// UI connection delivering prompt and final-disposition notifications.
    ui: SocketPeer,
}

impl Live {
    fn stop(self) -> Result<(), Error> {
        drop(self.ui);
        kill(
            Pid::from_raw(self.daemon.pid().try_into()?),
            Signal::SIGTERM,
        )?;
        self.daemon.finish()?;
        Ok(())
    }
}

fn launch(fixture: &DeterministicFixture, runtime: &Path, session: &str) -> Result<Live, Error> {
    let socket = socket_path(runtime, session);
    let mut command = cli(fixture);
    command
        .env("XDG_RUNTIME_DIR", runtime)
        .env("TAU_HARNESS_STATE_DIR", fixture.harness_state_dir())
        .env(
            "TAU_HARNESS_CONFIG_FILE",
            fixture.config_dir().join("harness.yaml"),
        );
    let daemon = spawn_serve(fixture, &socket, session, command)?;
    let session: SessionId = session.parse()?;
    let mut ui = connect_session_ui(
        &socket,
        &[EventName::AGENT_MESSAGE_RECEIVED],
        Some(session.clone()),
    )?;
    wait_for_live_session(&mut ui, &session)?;
    Ok(Live {
        daemon,
        session,
        ui,
    })
}

fn wait_for_live_session(ui: &mut SocketPeer, session: &SessionId) -> Result<(), Error> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let observed = recv_observed_before(ui, deadline)?;
        if let Event::SessionReplayComplete(complete) = observed.event
            && !observed.replay
        {
            assert_eq!(&complete.session_id, session);
            assert!(complete.error.is_none(), "{complete:?}");
            return Ok(());
        }
    }
}

fn socket_path(runtime: &Path, session: &str) -> PathBuf {
    runtime
        .join("tau/harnesses/sockets")
        .join(blake3::hash(session.as_bytes()).to_hex().to_string())
        .with_extension("sock")
}

fn fixture(name: &str, scenario: ScenarioV2) -> Result<DeterministicFixture, Error> {
    let fixture = DeterministicFixture::new_session_message(name, &scenario, FAKE_PROVIDER)?;
    let config_path = fixture.config_dir().join("harness.yaml");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&config_path)?)?;
    config["inter_session"] = json!({"allow_project_roots":["/**"]});
    let roles = &mut config["agents"]["role_groups"]["e2e"]["roles"];
    roles["deterministic-main"]["main_priority"] = json!(10);
    roles["deterministic-main"]["tools"] = json!([
        "session_list",
        "session_connect",
        "message",
        "message_release",
        "route"
    ]);
    roles["deterministic-worker"]["tools"] = json!(["message"]);
    std::fs::write(config_path, serde_json::to_vec_pretty(&config)?)?;
    Ok(fixture)
}

// A successful route call confirms receipt, not completion of worker inference.
// Start a separate cursor before the call to capture either completion order.
fn observe_worker(runtime: &Path, session: &SessionId) -> Result<SocketPeer, Error> {
    let mut ui = connect_session_ui(
        &socket_path(runtime, session.as_str()),
        &[],
        Some(session.clone()),
    )?;
    wait_for_live_session(&mut ui, session)?;
    Ok(ui)
}

fn route_wake(action: &str) -> ScenarioActionV2 {
    ScenarioActionV2::Text {
        user_text: action.into(),
        response: "Noted the route change.".into(),
    }
}

fn defer_message_wakes(fixture: &DeterministicFixture) -> Result<(), Error> {
    let path = fixture.config_dir().join("harness.yaml");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    // Let the driver collect input explicitly without a race with receiver
    // inference.
    config["notification_delivery"]["agent_message"] = json!({
        "idle_ms": 3_600_000, "wait_any_ms": 3_600_000, "wait_tool_ms": 3_600_000
    });
    std::fs::write(path, serde_json::to_vec_pretty(&config)?)?;
    Ok(())
}

fn drive(live: &mut Live, agent: &str, label: &str) -> Result<(), Error> {
    let id: AgentId = agent.parse()?;
    let ctx = if [MAIN_A, MAIN_B].contains(&agent) {
        "main"
    } else {
        "worker"
    };
    let ui = &mut live.ui;
    ui.send(&HarnessInputMessage::emit(Event::UiPromptSubmitted(
        tau_proto::UiPromptSubmitted {
            response_schema: None,
            delivery_delay: None,
            literal: false,
            session_id: live.session.clone(),
            text: label.to_owned(),
            agent_id: id.clone(),
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: Some(ctx.to_owned()),
        },
    )))?;
    wait_for_turn(ui, id, Some(ctx), label)
}

fn wait_for_turn(
    ui: &mut SocketPeer,
    id: AgentId,
    ctx: Option<&str>,
    label: &str,
) -> Result<(), Error> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut submitted = false;
    let mut terminal = false;
    loop {
        match recv_observed_before(ui, deadline)?.event {
            Event::AgentPromptCreated(prompt)
                if prompt.agent_id == id
                    && ctx.is_none_or(|c| prompt.ctx_id.as_deref() == Some(c)) =>
            {
                if ctx.is_none() && !submitted {
                    assert!(prompt.context.flatten_iter().any(|item| matches!(item,tau_proto::ContextItem::Message(m) if m.content.iter().any(|p|matches!(p,tau_proto::ContentPart::Text{text} if text.contains(label))))));
                }
                submitted = true;
            }
            Event::ProviderResponseFinished(result)
                if submitted
                    && result.agent_id == id
                    && result.stop_reason == tau_proto::ProviderStopReason::EndTurn =>
            {
                terminal = true;
            }
            Event::AgentStatsUpdated(stats)
                if terminal
                    && stats.agent_id == id
                    && stats.runtime_state == AgentRuntimeState::Idle
                    && stats.tools.in_flight == 0 =>
            {
                return Ok(());
            }
            Event::ExtensionExited(exited) => {
                return Err(format!("provider exited during {label}: {exited:?}").into());
            }
            _ => {}
        }
    }
}

fn old_rpc_rejected(runtime: &Path, sender: &AgentId, recipient: &AgentId) -> Result<(), Error> {
    let mut socket = SocketPeer::connect(socket_path(runtime, SESSION_B))?;
    socket.send(&HarnessInputMessage::Hello(Hello {
        declaration_inspection: false,
        build_identity: None,
        protocol_version: tau_proto::PROTOCOL_VERSION,
        client_name: "tau-external-agent-message".parse()?,
        client_kind: ClientKind::External,
        expected_session_id: Some(SESSION_B.parse()?),
        capabilities: Vec::new(),
    }))?;
    assert!(matches!(
        socket.recv_timeout(Duration::from_secs(5))?,
        SocketReceive::Message { message: HarnessOutputMessage::SessionAccepted(accepted) }
            if accepted.session_id.as_str() == SESSION_B
    ));
    // A live, allowed caller claim alone cannot disclose metadata. Neither
    // request corresponds to an operation registered on the caller harness.
    use tau_proto::peer_consent::{PeerConsentProbe, PeerDirections, PeerEndpoint};
    let discovery = HarnessInputMessage::PeerSessionProbe(tau_proto::PeerSessionProbe {
        origin: Some(tau_proto::PeerProbeOrigin::Discover(SESSION_A.parse()?)),
        request_id: "unregistered".into(),
        session_id: SESSION_B.parse()?,
    });
    let consent = HarnessInputMessage::PeerConsentProbe(Box::new(PeerConsentProbe {
        directions: Some(PeerDirections::Outgoing),
        counterparty: PeerEndpoint {
            session: SESSION_A.parse()?,
            main: tau_proto::channel_route::RouteMember {
                agent: sender.clone(),
                creation: tau_proto::ObservationId::random(),
            },
        },
        request: tau_proto::ObservationId::random(),
        worker: None,
        lane: None,
    }));
    for probe in [discovery, consent] {
        socket.send(&probe)?;
        assert!(matches!(
            socket.recv_timeout(Duration::from_secs(5))?,
            SocketReceive::Message{message:HarnessOutputMessage::PeerSessionProbeResult(result)} if !result.available
        ));
    }
    socket.send(&HarnessInputMessage::ExternalAgentMessage(
        ExternalAgentMessageRequest {
            delivery_delay: Some(PULL_ONLY),
            request_id: OLD_RPC.to_owned(),
            message_id: OLD_RPC.parse()?,
            capability: "fixture-issued-no-legacy-capability".to_owned(),
            sender_session_id: SESSION_A.parse()?,
            sender_id: sender.clone(),
            recipient_session_id: SESSION_B.parse()?,
            recipient: ExternalAgentMessageRecipient::Exact(recipient.clone()),
            kind: tau_proto::AgentMessageKind::Message,
            sender_notice: None,
            message: OLD_RPC.to_owned().into(),
        },
    ))?;
    assert!(matches!(
        socket.recv_timeout(Duration::from_secs(5))?,
        SocketReceive::Message { message: HarnessOutputMessage::ExternalAgentMessageResult(result) }
            if result.request_id == OLD_RPC && result.recipient_id.is_none()
                && result.failure == Some(ExternalAgentMessageFailure::Rejected)
    ));
    Ok(())
}

fn peer(
    actions: &mut Vec<ScenarioActionV2>,
    label: &str,
    tool: &str,
    arguments: Value,
    rejected: bool,
) {
    append_peer(actions, label, tool, arguments, rejected, None);
}

fn append_peer(
    actions: &mut Vec<ScenarioActionV2>,
    label: &str,
    tool: &str,
    arguments: Value,
    rejected: bool,
    generation_from_offer: Option<ToolCallId>,
) {
    let call_id = ToolCallId::new(label);
    actions.extend([
        ScenarioActionV2::PeerTool {
            user_text: label.to_owned(),
            call_id: call_id.clone(),
            tool: tool.to_owned(),
            arguments,
            generation_from_offer,
        },
        ScenarioActionV2::PeerToolResult { call_id, rejected },
    ]);
}

fn release(
    actions: &mut Vec<ScenarioActionV2>,
    label: &str,
    reference: Option<PeerMessageReviewReference>,
    rejected: bool,
) {
    let call_id = ToolCallId::new(label);
    actions.extend([
        ScenarioActionV2::PeerReviewRelease {
            user_text: label.to_owned(),
            call_id: call_id.clone(),
            allow: reference
                .is_none()
                .then_some(PeerMessageReviewAllow::Direction),
            reference,
            override_body: false,
        },
        ScenarioActionV2::PeerReviewReleaseResult { call_id, rejected },
    ]);
}

fn address(session: &str, agent: &str) -> String {
    format!("&{session}/@{agent}")
}

fn send_args(recipient: String, body: &str) -> Value {
    json!({
        "recipient_id": recipient,
        "message": body
    })
}

fn scenarios_a() -> Result<ScenarioV2, Error> {
    let b = format!("&{SESSION_B}");
    let bob = address(SESSION_B, WORKER_B);
    let mut main = Vec::new();
    peer(
        &mut main,
        "assign-local-worker",
        "route",
        json!({"operation":"assign","purpose":"Triage incoming reports","source":bob,"target":WORKER_A}),
        false,
    );
    for label in ["offer", "retry-offer"] {
        peer(
            &mut main,
            label,
            "session_connect",
            json!({"operation":"offer","peer":b}),
            false,
        );
    }
    peer(
        &mut main,
        "inspect-one-sided",
        "session_connect",
        json!({"operation":"inspect","peer":b}),
        false,
    );
    peer(
        &mut main,
        "send-one-sided",
        "message",
        send_args(b.clone(), ONE_SIDED),
        true,
    );
    peer(
        &mut main,
        "main-cannot-borrow-worker-route",
        "message",
        send_args(bob.clone(), SEPARATE_MAIN_BODY),
        false,
    );
    release(
        &mut main,
        "deny-retargeting-legacy-hold",
        Some(review_ref(MAIN_A)?),
        true,
    );
    peer(
        &mut main,
        "inspect-bilateral",
        "session_connect",
        json!({"operation":"inspect","peer":b}),
        false,
    );
    append_peer(
        &mut main,
        "revoke",
        "session_connect",
        json!({"operation":"revoke","peer":b}),
        false,
        Some(ToolCallId::new("offer")),
    );
    let mut worker = vec![route_wake("prepare worker"), route_wake("route-added")];
    for (label, target, body, rejected) in [
        ("missing-reciprocal", &bob, "one worker route only", true),
        ("first-worker-send", &bob, FIRST_WORKER, false),
        ("blocked-worker", &bob, BLOCKED_WORKER, true),
        ("send-worker-lane", &bob, WORKER_BODY, false),
        ("send-after-cold-boot", &bob, REPLAY_BODY, false),
        ("send-after-revocation", &bob, "revoked worker lane", true),
    ] {
        peer(
            &mut worker,
            label,
            "message",
            send_args(target.clone(), body),
            rejected,
        );
        if matches!(body, FIRST_WORKER | WORKER_BODY) {
            worker.push(ScenarioActionV2::Text {
                user_text: label.into(),
                response: "Received the reply.".into(),
            });
        }
    }
    Ok(ScenarioV2::new(
        "peer-cutover-a",
        vec![
            ScenarioLaneV2 {
                ctx_id: "main".to_owned(),
                actions: main,
            },
            ScenarioLaneV2 {
                ctx_id: "worker".to_owned(),
                actions: worker,
            },
        ],
    ))
}

fn scenarios_b() -> Result<ScenarioV2, Error> {
    let a = format!("&{SESSION_A}");
    let mut main = Vec::new();
    release(&mut main, "release-local", Some(review_ref(MAIN_B)?), false);
    peer(
        &mut main,
        "assign-local-worker",
        "route",
        json!({"operation":"assign","purpose":"Triage incoming reports","source":address(SESSION_A, WORKER_A),"target":WORKER_B}),
        false,
    );
    for label in ["accept", "retry-accept"] {
        peer(
            &mut main,
            label,
            "session_connect",
            json!({"operation":"accept","peer":a}),
            false,
        );
    }
    peer(
        &mut main,
        "inspect-revoked",
        "session_connect",
        json!({"operation":"inspect","peer":a}),
        false,
    );
    peer(
        &mut main,
        "send-after-peer-revocation",
        "message",
        send_args(a, REVERSE_REVOKED),
        true,
    );
    let mut worker = Vec::new();
    for (label, body, rejected) in [
        ("direct-reply", DIRECT_REPLY, false),
        ("blocked-reply", BLOCKED_REPLY, true),
        ("connected-reply", CONNECTED_REPLY, false),
    ] {
        peer(
            &mut worker,
            label,
            "message",
            send_args(address(SESSION_A, WORKER_A), body),
            rejected,
        );
    }
    worker.push(ScenarioActionV2::Text {
        user_text: "read worker inbox".into(),
        response: "I read the messages.".into(),
    });
    peer(
        &mut worker,
        "reply-after-cold-boot",
        "message",
        send_args(address(SESSION_A, WORKER_A), MIXED_REPLY),
        false,
    );
    Ok(ScenarioV2::new(
        "peer-cutover-b",
        vec![
            ScenarioLaneV2 {
                ctx_id: "main".to_owned(),
                actions: main,
            },
            ScenarioLaneV2 {
                ctx_id: "worker".to_owned(),
                actions: worker,
            },
        ],
    ))
}

fn review_ref(main: &str) -> Result<PeerMessageReviewReference, Error> {
    Ok(PeerMessageReviewReference {
        main_agent_id: main.parse()?,
        durable_event_seq: 1,
    })
}

fn legacy_inbound() -> Result<AgentMessageReceived, Error> {
    seeded_review(
        Some(SESSION_A),
        MAIN_A,
        MAIN_B,
        INBOUND,
        PeerMessageReview::Pending {
            intended_recipient: WORKER_B.parse()?,
        },
    )
}

fn legacy_outbound(target: &str, body: &str) -> Result<AgentMessageReceived, Error> {
    seeded_review(
        None,
        WORKER_A,
        MAIN_A,
        body,
        PeerMessageReview::Outbound {
            pinned: None,
            recipient_session_id: SESSION_B.parse()?,
            recipient: ExternalAgentMessageRecipient::Exact(target.parse()?),
        },
    )
}

fn seeded_review(
    sender_session: Option<&str>,
    sender: &str,
    recipient: &str,
    body: &str,
    review: PeerMessageReview,
) -> Result<AgentMessageReceived, Error> {
    Ok(AgentMessageReceived {
        peer_address: None,
        intended_recipient: None,
        route_request: None,
        delivery_delay: Some(PULL_ONLY),
        message_id: format!("old-review-{sender}").parse()?,
        sender_id: sender.parse()?,
        sender_session_id: sender_session.map(str::parse).transpose()?,
        cli_origin: None,
        recipient_id: recipient.parse()?,
        kind: tau_proto::AgentMessageKind::Message,
        watch_provider_status: None,
        watch_work_status: None,
        watch_long_wait: None,
        watch_lifecycle: None,
        sender_notice: None,
        recipient_notice: None,
        peer_review: Some(review),
        message: body.to_owned().into(),
    })
}

fn seed(
    fixture: &DeterministicFixture,
    session: &str,
    main: &str,
    workers: &[&str],
    hold: AgentMessageReceived,
) -> Result<(), Error> {
    let mut sessions =
        tau_core::SessionStore::open_fixture(fixture.harness_state_dir().join("sessions"))?;
    sessions.record_session_meta(session)?;
    let mut agents =
        tau_core::AgentStore::open_fixture(fixture.harness_state_dir().join("agents"))?;
    agents.bind_trace_origin(session.parse()?, &fixture.root().canonicalize()?);
    for agent in std::iter::once(main).chain(workers.iter().copied()) {
        let role = if agent == main {
            "deterministic-main"
        } else {
            "deterministic-worker"
        };
        agents.append_agent_event(
            agent,
            None,
            Event::AgentStarted(AgentStarted {
                creator: Some(tau_proto::AgentCreator::default()),
                agent_id: agent.parse()?,
                parent_agent: None,
                role: role.to_owned(),
                display_name: None,
                metadata: Vec::new(),
                ephemeral: false,
            }),
        )?;
        sessions.append_session_event(
            session,
            None,
            Event::SessionAgentLoaded(SessionAgentLoaded {
                main: agent == main,
                session_id: session.parse()?,
                agent_id: agent.parse()?,
                agent_initialization_id: format!("init-{agent}").parse()?,
                ephemeral: false,
            }),
        )?;
    }
    let stored = agents.append_agent_event(main, None, Event::AgentMessageReceived(hold))?;
    assert_eq!(stored.seq.get(), 1);
    Ok(())
}

fn snapshot(
    fixture: &DeterministicFixture,
    session: &str,
) -> Result<DurableSessionSnapshot, Error> {
    DurableSessionSnapshot::load(fixture.harness_state_dir(), &session.parse()?)
}

fn receives<'s>(snapshot: &'s DurableSessionSnapshot, text: &str) -> Vec<&'s AgentMessageReceived> {
    snapshot
        .agent_events
        .values()
        .flatten()
        .filter_map(|record| match &record.event {
            Event::AgentMessageReceived(received) if received.message.body() == text => {
                Some(received)
            }
            _ => None,
        })
        .collect()
}

fn sent_count(snapshot: &DurableSessionSnapshot, text: &str) -> usize {
    snapshot.agent_events.values().flatten().filter(|record| {
        matches!(&record.event, Event::AgentMessageSent(sent) if sent.message.body() == text)
    }).count()
}

fn assert_receipts(
    snapshot: &DurableSessionSnapshot,
    body: &str,
    sender: &str,
    recipient: &str,
    review: Option<PeerMessageReview>,
) -> Result<(), Error> {
    let found = receives(snapshot, body)
        .into_iter()
        .filter(|receipt| receipt.recipient_id.as_str() == recipient)
        .collect::<Vec<_>>();
    let [receipt] = found.as_slice() else {
        return Err(format!("expected one {body:?} receipt for {recipient}: {found:?}").into());
    };
    assert_eq!(receipt.sender_id.as_str(), sender);
    assert_eq!(receipt.peer_review, review);
    Ok(())
}

/// Check both journals after shutdown, independently of the live tool result.
fn assert_peer_address(
    a: &DurableSessionSnapshot,
    received: &AgentMessageReceived,
    addressed: Option<&str>,
) -> Result<(), Error> {
    let address = match addressed {
        Some(id) => ExternalAgentMessageRecipient::Exact(id.parse()?),
        None => ExternalAgentMessageRecipient::BareEntrypoint,
    };
    assert_eq!(received.peer_address.as_ref(), Some(&address));
    let mut sent = a
        .agent_events
        .values()
        .flatten()
        .filter_map(|e| match &e.event {
            Event::AgentMessageSent(s) if s.message_id == received.message_id => Some(s),
            _ => None,
        });
    let record = sent.next().ok_or("missing sender projection")?;
    assert!(sent.next().is_none());
    assert_eq!(record.peer_address.as_ref(), Some(&address));
    assert_eq!(
        record.recipient,
        tau_proto::AgentMessageRecipient::ExternalAgent {
            session_id: SESSION_B.parse()?,
            agent_id: received.recipient_id.clone(),
        }
    );
    Ok(())
}

fn assert_main_landing(
    a: &DurableSessionSnapshot,
    b: &DurableSessionSnapshot,
    call: &str,
    body: &str,
) -> Result<(), Error> {
    assert_receipts(b, body, MAIN_A, MAIN_B, None)?;
    let received = receives(b, body);
    assert_eq!(received.len(), 1);
    let receipt = received[0];
    assert_eq!(
        receipt.intended_recipient.as_ref().map(AgentId::as_str),
        Some(WORKER_B)
    );
    assert_peer_address(a, receipt, Some(WORKER_B))?;
    assert_eq!(receipt.delivery_delay, None);
    assert_eq!(sent_count(a, body), 1);
    assert_tool_landing(a, call, MAIN_B, &receipt.message_id)
}

fn assert_tool_landing(
    a: &DurableSessionSnapshot,
    call: &str,
    actual: &str,
    message_id: &tau_proto::AgentMessageId,
) -> Result<(), Error> {
    let result = tool_result(a, MAIN_A, call)?;
    assert_eq!(
        tau_proto::cbor_field(result, "recipient"),
        Some(&CborValue::Text(format!("{SESSION_B}/{actual}")))
    );
    assert_eq!(
        tau_proto::cbor_field(result, "msg_id"),
        Some(&CborValue::Text(message_id.to_string()))
    );
    Ok(())
}

fn tool_result<'s>(
    snapshot: &'s DurableSessionSnapshot,
    agent: &str,
    call: &str,
) -> Result<&'s CborValue, Error> {
    let id: AgentId = agent.parse()?;
    let call = ToolCallId::new(call);
    let found = snapshot.agent_events[&id]
        .iter()
        .filter_map(|record| match &record.event {
            Event::ProviderToolResult(result) if result.call_id == call => Some(&result.result),
            _ => None,
        })
        .collect::<Vec<_>>();
    match found.as_slice() {
        [result] => Ok(result),
        _ => Err(format!("expected one tool terminal for {call}: {found:?}").into()),
    }
}

fn worker_error<'a>(a: &'a DurableSessionSnapshot, call: &str) -> Result<&'a str, Error> {
    a.agent_events[&WORKER_A.parse::<AgentId>()?]
        .iter()
        .find_map(|e| match &e.event {
            Event::ProviderToolError(err) if err.call_id == ToolCallId::new(call) => {
                let body = err
                    .details
                    .as_ref()
                    .and_then(|d| tau_proto::cbor_field(d, "body"))
                    .and_then(CborValue::as_text);
                Some(body.unwrap_or(&err.message))
            }
            _ => None,
        })
        .ok_or_else(|| format!("Missing worker error {call}").into())
}

fn assert_fallback(
    a: &DurableSessionSnapshot,
    b: &DurableSessionSnapshot,
    call: &str,
    body: &str,
) -> Result<(), Error> {
    let received = receives(b, body);
    assert_eq!(received.len(), 1);
    let r = received[0];
    assert_eq!(r.recipient_id.as_str(), MAIN_B);
    assert_eq!(r.sender_id.as_str(), WORKER_A);
    assert_eq!(
        r.sender_session_id.as_ref().map(SessionId::as_str),
        Some(SESSION_A)
    );
    assert_eq!(
        r.intended_recipient.as_ref().map(AgentId::as_str),
        Some(WORKER_B)
    );
    assert!(r.route_request.is_none() && r.peer_review.is_none());
    assert_eq!(sent_count(a, body), 1);
    assert_peer_address(a, r, Some(WORKER_B))?;
    let result = worker_error(a, call)?;
    assert!(
        result.contains("Do not resend automatically")
            && result.contains(MAIN_B)
            && result.contains(WORKER_B),
        "{result}"
    );
    Ok(())
}

#[test]
fn deterministic_missing_worker_route_stays_local_until_a_fresh_send() -> Result<(), Error> {
    worker_journey(false)
}

#[test]
fn deterministic_connected_worker_falls_back_to_main_without_a_second_grant() -> Result<(), Error> {
    worker_journey(true)
}

fn worker_journey(connected: bool) -> Result<(), Error> {
    let mut ma = vec![];
    let mut mb = vec![];
    let mut wa = vec![];
    const OTHER_A: &str = "fixture-other-a";
    let bob = address(SESSION_B, WORKER_B);
    let amy = address(SESSION_A, WORKER_A);
    if connected {
        peer(
            &mut ma,
            "offer",
            "session_connect",
            json!({"operation":"offer","peer":format!("&{SESSION_B}")}),
            false,
        );
        peer(
            &mut mb,
            "accept",
            "session_connect",
            json!({"operation":"accept","peer":format!("&{SESSION_A}")}),
            false,
        );
    }
    // Neither an ingress-only denial nor a different delegate constitutes
    // the initiating worker's own outbound decision.
    let unrelated = if connected {
        json!({"operation":"deny","source":bob,"purpose":"ignore inbound reports"})
    } else {
        json!({"operation":"forward","source":bob,"target":OTHER_A,"purpose":"other delegate"})
    };
    peer(&mut ma, "other rule", "route", unrelated, false);
    peer(
        &mut wa,
        "first contact",
        "message",
        json!({"recipient_id":bob,"message":"local body only","attachments":[{"blob":"123456789abcdef012345678"}],"attachment_mode":"reference"}),
        true,
    );
    peer(
        &mut ma,
        "deny pair",
        "route",
        json!({"operation":"deny","source":bob,"target":WORKER_A,"purpose":"keep this local"}),
        false,
    );
    wa.push(route_wake("read denial"));
    peer(
        &mut wa,
        "blocked",
        "message",
        send_args(bob.clone(), "blocked body"),
        true,
    );
    append_peer(
        &mut ma,
        "clear pair",
        "route",
        json!({"operation":"clear"}),
        false,
        Some(ToolCallId::new("deny pair")),
    );
    peer(
        &mut ma,
        "grant pair",
        "route",
        json!({"operation":"forward","source":bob,"target":WORKER_A,"purpose":"handle the issue privately"}),
        false,
    );
    peer(
        &mut wa,
        "fresh retry",
        "message",
        send_args(bob.clone(), "first authorized copy"),
        true,
    );
    peer(
        &mut mb,
        "deny inbound",
        "route",
        json!({"operation":"deny","source":amy,"purpose":"stop reports"}),
        false,
    );
    peer(
        &mut wa,
        "inbound blocked",
        "message",
        send_args(bob.clone(), "blocked at destination"),
        true,
    );
    peer(
        &mut mb,
        "delegate",
        "route",
        json!({"operation":"forward","source":amy,"target":WORKER_B,"purpose":"receive reports"}),
        false,
    );
    peer(
        &mut wa,
        "direct",
        "message",
        send_args(bob, "new report"),
        false,
    );
    peer(&mut mb, "traffic", "route", json!({}), false);
    let lane = |id: &str, actions| ScenarioLaneV2 {
        ctx_id: id.into(),
        actions,
    };
    let a = fixture(
        SESSION_A,
        ScenarioV2::new(
            "requesting-worker",
            vec![lane("main", ma), lane("worker", wa)],
        ),
    )?;
    let b = fixture(
        SESSION_B,
        ScenarioV2::new("reciprocal-worker", vec![lane("main", mb)]),
    )?;
    seed(
        &a,
        SESSION_A,
        MAIN_A,
        &[WORKER_A, OTHER_A],
        legacy_outbound(OTHER_B, OUTBOUND)?,
    )?;
    seed(&b, SESSION_B, MAIN_B, &[WORKER_B], legacy_inbound()?)?;
    defer_message_wakes(&a)?;
    defer_message_wakes(&b)?;
    let mut left = launch(&a, a.runtime_dir(), SESSION_A)?;
    let mut right = launch(&b, a.runtime_dir(), SESSION_B)?;
    if connected {
        drive(&mut left, MAIN_A, "offer")?;
        drive(&mut right, MAIN_B, "accept")?;
    }
    drive(&mut left, MAIN_A, "other rule")?;
    // Missing grants and targeted denials require no peer preflight.
    right.stop()?;
    drive(&mut left, WORKER_A, "first contact")?;
    drive(&mut left, MAIN_A, "deny pair")?;
    drive(&mut left, WORKER_A, "read denial")?;
    if connected {
        left.stop()?;
        left = launch(&a, a.runtime_dir(), SESSION_A)?;
    }
    drive(&mut left, WORKER_A, "blocked")?;
    drive(&mut left, MAIN_A, "clear pair")?;
    let mut right = launch(&b, a.runtime_dir(), SESSION_B)?;
    drive(&mut left, MAIN_A, "grant pair")?;
    drive(&mut left, WORKER_A, "fresh retry")?;
    drive(&mut right, MAIN_B, "deny inbound")?;
    drive(&mut left, WORKER_A, "inbound blocked")?;
    drive(&mut right, MAIN_B, "delegate")?;
    drive(&mut left, WORKER_A, "direct")?;
    drive(&mut right, MAIN_B, "traffic")?;
    left.stop()?;
    right.stop()?;
    a.assert_consumed()?;
    b.assert_consumed()?;
    let sa = snapshot(&a, SESSION_A)?;
    let sb = snapshot(&b, SESSION_B)?;
    let traffic: Value = tool_result(&sb, MAIN_B, "traffic")?.deserialized()?;
    let rule = &traffic["assignments"][0];
    assert_eq!(rule["source"], amy);
    assert_eq!(rule["stats"]["hits"], 1);
    assert!(worker_error(&sa, "blocked")?.contains("denied"));
    assert!(worker_error(&sa, "first contact")?.contains("route-change note"));
    let local = sa
        .agent_events
        .values()
        .flatten()
        .filter_map(|e| match &e.event {
            Event::AgentMessageReceived(m)
                if m.sender_id.as_str() == WORKER_A && m.peer_review.is_none() =>
            {
                Some(m)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(local.len(), 1);
    assert!(
        local[0].route_request.is_none()
            && local[0]
                .message
                .body()
                .contains("local body only\n<tau-blob:123456789abcdef012345678>")
    );
    for text in ["I denied", "removed your sending denial", "I assigned"] {
        assert!(sa.agent_events.values().flatten().any(|e| {
            matches!(&e.event, Event::AgentMessageReceived(m)
                if m.recipient_id.as_str() == WORKER_A && m.message.body().contains(text)
                    && m.delivery_delay.is_none() && m.route_request.is_none())
        }));
    }
    assert!(!sb.agent_events.values().flatten().any(|e| {
        matches!(&e.event, Event::AgentMessageReceived(m)
            if m.route_request.is_some() || m.message.body().contains("local body only")
                || m.message.body().contains("123456789abcdef012345678"))
    }));
    for text in ["blocked body", "blocked at destination"] {
        assert_eq!(sent_count(&sa, text), 0);
        assert!(receives(&sb, text).is_empty());
    }
    assert_fallback(&sa, &sb, "fresh retry", "first authorized copy")?;
    assert_receipts(&sb, "new report", WORKER_A, WORKER_B, None)?;
    let direct = receives(&sb, "new report")[0];
    assert_peer_address(&sa, direct, Some(WORKER_B))?;
    assert!(direct.intended_recipient.is_none());
    Ok(())
}

/// Match the IDs returned to Python to the addressed agents' durable receipts,
/// before and after a bilateral grant. The outer exec alone owns a transcript
/// call.
#[cfg(feature = "codemode-integration-tests")]
#[test]
fn deterministic_peer_cutover_nested_message_receipts() -> Result<(), Error> {
    use tau_e2e_tests::scenario::{EXEC_AGENT_MESSAGES, EXEC_CONNECTED_MESSAGE};
    let mut alice = vec![];
    peer(
        &mut alice,
        "nested",
        "exec",
        json!({"code":EXEC_AGENT_MESSAGES}),
        false,
    );
    peer(
        &mut alice,
        "offer",
        "session_connect",
        json!({"operation":"offer","peer":format!("&{SESSION_B}")}),
        false,
    );
    peer(
        &mut alice,
        "connected",
        "exec",
        json!({"code":EXEC_CONNECTED_MESSAGE}),
        false,
    );
    let mut bob = vec![];
    peer(
        &mut bob,
        "accept",
        "session_connect",
        json!({"operation":"accept","peer":format!("&{SESSION_A}")}),
        false,
    );
    let make = |name, actions| {
        let fixture = fixture(
            name,
            ScenarioV2::new(
                name,
                vec![ScenarioLaneV2 {
                    ctx_id: "main".into(),
                    actions,
                }],
            ),
        )?;
        defer_message_wakes(&fixture)?;
        Ok::<_, Error>(fixture)
    };
    let a = make("nested-a", alice)?;
    let b = make("nested-b", bob)?;
    let config_path = a.config_dir().join("harness.yaml");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&config_path)?)?;
    config["codemode"] = json!("hybrid");
    config["agents"]["role_groups"]["e2e"]["roles"]["deterministic-main"]["tools"] =
        json!(["message", "session_connect", "exec"]);
    std::fs::write(config_path, serde_json::to_vec(&config)?)?;
    seed(
        &a,
        SESSION_A,
        MAIN_A,
        &[WORKER_A],
        legacy_outbound(OTHER_B, OUTBOUND)?,
    )?;
    seed(&b, SESSION_B, MAIN_B, &[], legacy_inbound()?)?;
    let mut first = launch(&a, a.runtime_dir(), SESSION_A)?;
    let mut second = launch(&b, a.runtime_dir(), SESSION_B)?;
    drive(&mut first, MAIN_A, "nested")?;
    drive(&mut first, MAIN_A, "offer")?;
    drive(&mut second, MAIN_B, "accept")?;
    drive(&mut first, MAIN_A, "connected")?;
    first.stop()?;
    second.stop()?;
    a.assert_consumed()?;
    b.assert_consumed()?;
    let a = snapshot(&a, SESSION_A)?;
    let b = snapshot(&b, SESSION_B)?;
    for snap in [&a, &b] {
        assert!(receives(snap, "unauthorized").is_empty());
    }
    for (snap, to, body, outer) in [
        (&a, WORKER_A, "nested text", "nested"),
        (
            &a,
            WORKER_A,
            "<tau-blob:0123456789abcdef01234567>",
            "nested",
        ),
        (&b, MAIN_B, "nested direct", "nested"),
        (&b, MAIN_B, "nested connected", "connected"),
    ] {
        assert_receipts(snap, body, MAIN_A, to, None)?;
        let result = tool_result(&a, MAIN_A, outer)?
            .as_text()
            .ok_or("missing Python output")?;
        assert!(
            result.contains(receives(snap, body)[0].message_id.as_str()),
            "{result}"
        );
    }
    Ok(())
}

/// Each daemon independently approves the same logical direction. A callback
/// travels the other way but grants no reverse visibility or delivery.
#[test]
fn deterministic_directional_peer_policy() -> Result<(), Error> {
    for agree in [true, false] {
        let make = |session, remote, rejected, send| {
            let mut actions = Vec::new();
            peer(&mut actions, "list", "session_list", json!({}), false);
            peer(
                &mut actions,
                "inspect",
                "session_connect",
                json!({"operation":"inspect","peer":format!("&{remote}")}),
                !agree,
            );
            peer(
                &mut actions,
                send,
                "message",
                send_args(format!("&{remote}"), send),
                rejected,
            );
            fixture(
                session,
                ScenarioV2::new(
                    "directional",
                    vec![ScenarioLaneV2 {
                        ctx_id: "main".into(),
                        actions,
                    }],
                ),
            )
        };
        let a = make(SESSION_A, SESSION_B, !agree, "forward")?;
        let b = make(SESSION_B, SESSION_A, true, "reply")?;
        let left = a.root().canonicalize()?;
        let right = b.root().canonicalize()?;
        for (f, permissions) in [
            (
                &a,
                json!({"outgoing":[{"project_root":left,"allow_project_roots":[right]}]}),
            ),
            (
                &b,
                json!({"incoming":[{"project_root":if agree{&right}else{&left},"allow_project_roots":[if agree{&left}else{&right}]}]}),
            ),
        ] {
            defer_message_wakes(f)?;
            let path = f.config_dir().join("harness.yaml");
            let mut config: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
            config["inter_session"] = json!({"permissions":permissions});
            std::fs::write(path, serde_json::to_vec_pretty(&config)?)?;
        }
        seed(
            &a,
            SESSION_A,
            MAIN_A,
            &[],
            legacy_outbound(OTHER_B, OUTBOUND)?,
        )?;
        seed(&b, SESSION_B, MAIN_B, &[], legacy_inbound()?)?;
        let mut left = launch(&a, a.runtime_dir(), SESSION_A)?;
        let mut right = launch(&b, a.runtime_dir(), SESSION_B)?;
        for label in ["list", "inspect"] {
            drive(&mut left, MAIN_A, label)?;
            drive(&mut right, MAIN_B, label)?;
        }
        drive(&mut left, MAIN_A, "forward")?;
        drive(&mut right, MAIN_B, "reply")?;
        left.stop()?;
        right.stop()?;
        a.assert_consumed()?;
        b.assert_consumed()?;
        let a = snapshot(&a, SESSION_A)?;
        let b = snapshot(&b, SESSION_B)?;
        assert_eq!(receives(&b, "forward").len(), usize::from(agree));
        assert!(receives(&a, "reply").is_empty());
        for (history, main, current, remote, visible) in [
            (&a, MAIN_A, SESSION_A, SESSION_B, agree),
            (&b, MAIN_B, SESSION_B, SESSION_A, false),
        ] {
            let list = tool_result(history, main, "list")?;
            let Some(CborValue::Array(entries)) = tau_proto::cbor_field(list, "sessions") else {
                panic!("bad session list: {list:?}")
            };
            let has = |id: &str| {
                entries
                    .iter()
                    .any(|v| tau_proto::cbor_text_field(v, "session_id").as_deref() == Some(id))
            };
            assert!(has(current), "{list:?}");
            assert_eq!(has(remote), visible, "{list:?}");
        }
    }
    Ok(())
}
