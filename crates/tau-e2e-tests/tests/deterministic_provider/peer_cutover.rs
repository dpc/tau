//! Two independent foreground daemons, sharing only private socket discovery.

use std::path::Path;

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde_json::{Value, json};
use tau_e2e_tests::DurableSessionSnapshot;
use tau_proto::channel_route::RouteRequestReceipt;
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

fn direct_route_decision(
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
            tool: "route".into(),
            arguments,
            generation_from_offer: None,
        },
        ScenarioActionV2::PeerToolResult {
            call_id,
            rejected: false,
        },
    ]);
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
    drive_pending_route_request(&mut first_b)?;
    wait_for_turn(&mut first_a.ui, WORKER_A.parse()?, None, "reciprocal route")?;
    drive(&mut first_a, WORKER_A, "first-worker-send")?;
    drive(&mut first_a, MAIN_A, "offer")?;
    drive(&mut first_a, MAIN_A, "retry-offer")?;
    drive(&mut first_a, MAIN_A, "inspect-one-sided")?;
    drive(&mut first_a, MAIN_A, "send-one-sided")?;
    drive(&mut first_b, MAIN_B, "accept")?;
    drive(&mut first_a, MAIN_A, "main-cannot-borrow-worker-route")?;
    // Consume the main-addressed input before the restart recovery cut.
    drive(&mut first_b, MAIN_B, "retry-accept")?;
    drive(&mut first_a, WORKER_A, "send-worker-lane")?;
    drive(&mut first_a, MAIN_A, "deny-retargeting-legacy-hold")?;
    drive(&mut first_b, WORKER_B, "read worker inbox")?;
    first_b.stop()?;
    first_a.stop()?;
    defer_message_wakes(&a)?;
    let a_before = snapshot(&a, SESSION_A)?;
    let b_before = snapshot(&b, SESSION_B)?;
    assert!(receives(&b_before, "one worker route only").is_empty());
    assert!(receives(&b_before, ONE_SIDED).is_empty());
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
    config["create_main_on_serve"] = json!(true);
    let roles = &mut config["agents"]["role_groups"]["e2e"]["roles"];
    roles["deterministic-main"]["main_priority"] = json!(10);
    roles["deterministic-main"]["tools"] =
        json!(["session_connect", "message", "message_release", "route"]);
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

fn drive_pending_route_request(live: &mut Live) -> Result<(), Error> {
    drive_pending_receipt(&mut live.ui, &live.session, MAIN_B, |r| {
        matches!(r, RouteRequestReceipt::Requested { .. })
    })
}

fn drive_pending_receipt(
    ui: &mut SocketPeer,
    session: &SessionId,
    recipient: &str,
    matches_receipt: impl Fn(&RouteRequestReceipt) -> bool,
) -> Result<(), Error> {
    let id: AgentId = recipient.parse()?;
    let deadline = Instant::now() + Duration::from_secs(10);
    let body = loop {
        if let Event::AgentMessageReceived(message) = recv_observed_before(ui, deadline)?.event
            && message.recipient_id == id
            && message
                .route_request
                .as_deref()
                .is_some_and(&matches_receipt)
        {
            break message.message;
        }
    };
    ui.send(&HarnessInputMessage::emit(Event::UiPromptSubmitted(
        tau_proto::UiPromptSubmitted {
            delivery_delay: Some(tau_proto::UiPromptDelivery::Delay(Duration::ZERO)),
            literal: false,
            session_id: session.clone(),
            text: String::new(),
            agent_id: id.clone(),
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: None,
        },
    )))?;
    wait_for_turn(ui, id, None, body.body())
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
        if label == "missing-reciprocal" {
            worker.push(ScenarioActionV2::Text {
                user_text: label.into(),
                response: "I can now retry.".into(),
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
    direct_route_decision(
        &mut main,
        "release-local",
        "assign-local-worker",
        json!({"operation":"assign","purpose":"Triage incoming reports","source":address(SESSION_A, WORKER_A),"target":WORKER_B}),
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
    let mut worker = vec![ScenarioActionV2::Text {
        user_text: "read worker inbox".into(),
        response: "I read the messages.".into(),
    }];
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

/// Missing routes produce two independently authenticated decisions, not a
/// pending send.
#[test]
fn deterministic_missing_worker_route_stays_local_until_a_fresh_send() -> Result<(), Error> {
    request_journey(Journey::Grant)
}

#[test]
fn deterministic_local_main_rejects_first_contact() -> Result<(), Error> {
    request_journey(Journey::RejectLocal)
}

#[test]
fn deterministic_remote_main_rejects_first_contact() -> Result<(), Error> {
    request_journey(Journey::RejectRemote)
}

#[test]
fn deterministic_existing_remote_assignment_needs_only_local_grant() -> Result<(), Error> {
    request_journey(Journey::RemoteAlreadyGranted)
}

#[test]
fn deterministic_lost_final_worker_receipt_recovers_once_after_restart() -> Result<(), Error> {
    request_journey(Journey::LoseFinalReceipt)
}
#[test]
fn deterministic_connected_worker_requests_missing_reciprocal_assignment() -> Result<(), Error> {
    request_journey(Journey::ConnectedWithLocalGrant)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Journey {
    Grant,
    RejectLocal,
    RejectRemote,
    RemoteAlreadyGranted,
    ConnectedWithLocalGrant,
    LoseFinalReceipt,
}

fn request_journey(case: Journey) -> Result<(), Error> {
    let reject_a = case == Journey::RejectLocal;
    let reject_b = case == Journey::RejectRemote;
    let lose_final = case == Journey::LoseFinalReceipt;
    let pregrant_b = case == Journey::RemoteAlreadyGranted || lose_final;
    // An immediate remote decision may share a turn with the local grant.
    // In those cases collect both explicitly instead of racing the scheduler.
    let collect_both = case == Journey::RemoteAlreadyGranted || reject_b;
    let connected = case == Journey::ConnectedWithLocalGrant;
    const ORIGINAL: &str = "local body only\n<tau-blob:123456789abcdef012345678>";
    const FRESH: &str = "fresh worker send after both decisions";
    let setup = |label: &str| ScenarioActionV2::Text {
        user_text: label.into(),
        response: "ready".into(),
    };
    let decision = |reject: bool| {
        if reject {
            json!({"operation":"reject","request":"$route-request"})
        } else {
            json!({"operation":"assign","request":"$route-request","purpose":"handle the issue privately"})
        }
    };
    let mut ma = vec![setup("prepare A")];
    let mut mb = vec![setup("prepare B")];
    if connected {
        peer(
            &mut ma,
            "assign before request",
            "route",
            json!({"operation":"assign","source":address(SESSION_B,WORKER_B),"target":WORKER_A,"purpose":"handle the issue privately"}),
            false,
        );
        peer(
            &mut ma,
            "offer before request",
            "session_connect",
            json!({"operation":"offer","peer": format!("&{SESSION_B}")}),
            false,
        );
        peer(
            &mut mb,
            "accept before request",
            "session_connect",
            json!({"operation":"accept","peer": format!("&{SESSION_A}")}),
            false,
        );
    } else {
        direct_route_decision(&mut ma, "prepare A", "local-decision", decision(reject_a));
    }
    if lose_final {
        for label in ["recover final receipt", "check completed request"] {
            peer(
                &mut ma,
                label,
                "route",
                json!({"operation":"notify","request":"$route-request"}),
                false,
            );
        }
    }
    if pregrant_b {
        peer(
            &mut mb,
            "pregrant",
            "route",
            json!({"operation":"assign","source":address(SESSION_A,WORKER_A),"target":WORKER_B,"purpose":"accept issue reports"}),
            false,
        );
    } else if !reject_a {
        direct_route_decision(
            &mut mb,
            if connected {
                "accept before request"
            } else {
                "prepare B"
            },
            "remote-decision",
            decision(reject_b),
        );
    }
    let mut wa = vec![];
    if connected {
        wa.push(setup("prepare worker"));
        wa.push(route_wake("route-added"));
    }
    peer(
        &mut wa,
        "request worker route",
        "message",
        json!({"recipient_id":address(SESSION_B, WORKER_B),"message":"local body only",
               "attachments":[{"blob":"123456789abcdef012345678"}],"attachment_mode":"reference"}),
        true,
    );
    if !connected && !reject_a && !collect_both {
        wa.push(route_wake("route-added"));
    }
    wa.push(setup("request worker route"));
    if !reject_a && !reject_b {
        peer(
            &mut wa,
            "fresh explicit retry",
            "message",
            send_args(address(SESSION_B, WORKER_B), FRESH),
            false,
        );
    }
    let lane = |id: &str, actions: Vec<ScenarioActionV2>| ScenarioLaneV2 {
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
        ScenarioV2::new(
            "reciprocal-worker",
            if reject_b {
                vec![
                    lane("main", mb),
                    lane(
                        "worker",
                        vec![setup("prepare receiver"), setup("prepare receiver")],
                    ),
                ]
            } else {
                vec![lane("main", mb)]
            },
        ),
    )?;
    seed(
        &a,
        SESSION_A,
        MAIN_A,
        &[WORKER_A],
        legacy_outbound(OTHER_B, OUTBOUND)?,
    )?;
    seed(&b, SESSION_B, MAIN_B, &[WORKER_B], legacy_inbound()?)?;
    let marker = a.root().join("artifacts/dropped-decision.json");
    if collect_both {
        defer_message_wakes(&a)?;
    }
    if !reject_b {
        defer_message_wakes(&b)?;
    }
    if lose_final {
        let path = a.config_dir().join("harness.yaml");
        let mut config: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        config["extensions"]["peer-decision-drop"] = json!({
            "command":[env!("CARGO_BIN_EXE_tau-e2e-peer-decision-drop")],"role":"tool","require":true,
            "config":{"marker":marker}
        });
        std::fs::write(path, serde_json::to_vec_pretty(&config)?)?;
    }
    let mut left = launch(&a, a.runtime_dir(), SESSION_A)?;
    let mut right = launch(&b, a.runtime_dir(), SESSION_B)?;
    let mut older = if case == Journey::Grant {
        Some(connect_versioned_session_ui(
            &socket_path(a.runtime_dir(), SESSION_A),
            &[
                EventName::AGENT_MESSAGE_RECEIVED,
                EventName::AGENT_MESSAGE_SENT,
            ],
            Some(SESSION_A.parse()?),
            tau_proto::ProtocolVersion::new(29, 23),
        )?)
    } else {
        None
    };
    drive(&mut left, MAIN_A, "prepare A")?;
    drive(&mut right, MAIN_B, "prepare B")?;
    if connected {
        drive(&mut left, WORKER_A, "prepare worker")?;
        let mut worker_observer = observe_worker(a.runtime_dir(), &left.session)?;
        drive(&mut left, MAIN_A, "assign before request")?;
        wait_for_turn(&mut worker_observer, WORKER_A.parse()?, None, "I assigned")?;
        drive(&mut left, MAIN_A, "offer before request")?;
        drive(&mut right, MAIN_B, "accept before request")?;
    }
    if reject_b {
        drive(&mut right, WORKER_B, "prepare receiver")?;
    }
    if pregrant_b {
        drive(&mut right, MAIN_B, "pregrant")?;
    }
    let observe = || {
        connect_session_ui(
            &socket_path(a.runtime_dir(), SESSION_A),
            &[EventName::AGENT_MESSAGE_RECEIVED],
            Some(SESSION_A.parse()?),
        )
    };
    // Keep a separate cursor so the main's terminal cannot consume an early
    // worker receipt from a pre-existing reciprocal assignment.
    let mut collected = if collect_both { Some(observe()?) } else { None };
    let mut audit = if lose_final { Some(observe()?) } else { None };
    drive(&mut left, WORKER_A, "request worker route")?;
    if collect_both {
        drive(&mut left, MAIN_A, "prepare A")?;
    }
    if !connected && !reject_a && !collect_both {
        wait_for_turn(
            &mut left.ui,
            WORKER_A.parse()?,
            None,
            "only the local grant",
        )?;
    }
    if !reject_a && !pregrant_b && !reject_b {
        drive_pending_route_request(&mut right)?;
    }
    if let Some(mut notices) = audit.take() {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Event::HarnessNotice(n) = recv_observed_before(&mut notices, deadline)?.event
                && n.message.contains("Worker decision notice pending")
            {
                let dropped: Value = serde_json::from_slice(&std::fs::read(&marker)?)?;
                assert!(
                    n.message
                        .contains(dropped["request"].as_str().ok_or("no dropped request")?)
                );
                assert_eq!(dropped["recipient"], WORKER_A);
                break;
            }
        }
        drop(notices);
        left.stop()?;
        left = launch(&a, a.runtime_dir(), SESSION_A)?;
        let mut observer = observe()?;
        loop {
            let event =
                recv_observed_before(&mut observer, Instant::now() + Duration::from_secs(5))?;
            if matches!(event.event, Event::SessionReplayComplete(_)) && !event.replay {
                break;
            }
        }
        drive(&mut left, MAIN_A, "recover final receipt")?;
        audit = Some(observer);
    }
    let outcome = if reject_a {
        "I rejected your route request"
    } else if reject_b {
        "rejected the reciprocal route"
    } else {
        "granted the reciprocal route"
    };
    if let Some(mut ui) = collected.take() {
        drive_pending_receipt(&mut ui, &left.session, WORKER_A, |r| {
            matches!(r, RouteRequestReceipt::PeerDecision { .. })
        })?;
    } else {
        wait_for_turn(
            audit.as_mut().unwrap_or(&mut left.ui),
            WORKER_A.parse()?,
            None,
            outcome,
        )?;
    }
    if lose_final {
        drive(&mut left, MAIN_A, "check completed request")?;
    }
    if !reject_a && !reject_b {
        drive(&mut left, WORKER_A, "fresh explicit retry")?;
    }
    if let Some(mut older) = older.take() {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut saw_purpose = false;
        loop {
            match recv_observed_before(&mut older, deadline)?.event {
                Event::AgentMessageReceived(m) => {
                    assert!(!matches!(
                        m.route_request.as_deref(),
                        Some(
                            RouteRequestReceipt::Requested { .. }
                                | RouteRequestReceipt::PeerDecision { .. }
                        )
                    ));
                    saw_purpose |= m.message.body().contains("handle the issue privately");
                }
                Event::AgentMessageSent(sent) if sent.message.body() == FRESH => {
                    break;
                }
                _ => {}
            }
        }
        assert!(
            saw_purpose,
            "29.23 still decodes ordinary assignment notices"
        );
    }
    left.stop()?;
    right.stop()?;
    let sa = snapshot(&a, SESSION_A)?;
    let sb = snapshot(&b, SESSION_B)?;
    if lose_final {
        assert_eq!(
            tool_result(&sa, MAIN_A, "check completed request")?,
            &CborValue::Text("requester already notified".into())
        );
        assert_eq!(sa.agent_events[&WORKER_A.parse::<AgentId>()?].iter().filter(|e| matches!(&e.event, Event::AgentMessageReceived(r) if matches!(r.route_request.as_deref(),Some(tau_proto::channel_route::RouteRequestReceipt::PeerDecision { .. })))).count(), 1);
    }
    assert!(sa.agent_events[&WORKER_A.parse::<AgentId>()?].iter().any(
        |e| matches!(&e.event,Event::AgentMessageReceived(m) if m.message.body().contains(outcome))
    ));
    assert_eq!(sent_count(&sa, ORIGINAL), 0);
    assert!(sa.agent_events.get(MAIN_A).into_iter().flatten().any(|e|matches!(&e.event,Event::AgentMessageReceived(m) if m.sender_id.as_str()==WORKER_A && m.message.body().contains(ORIGINAL))));
    assert!(!sb.agent_events.values().flatten().any(|e|matches!(&e.event,Event::AgentMessageReceived(m) if m.message.body().contains("local body only") || m.message.body().contains("123456789abcdef012345678"))));
    let count = usize::from(!reject_a && !reject_b);
    assert_eq!(sent_count(&sa, FRESH), count);
    assert_eq!(receives(&sb, FRESH).len(), count);
    a.assert_consumed()?;
    b.assert_consumed()?;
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
