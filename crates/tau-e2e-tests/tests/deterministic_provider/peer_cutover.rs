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
const NEW_HOLD: &str = "new worker body held independently at each main";
const ONE_SIDED: &str = "one-sided offer cannot authorize this send";
const REVERSE_REVOKED: &str = "reverse send after the peer revoked";
const WORKER_BODY: &str = "body addressed to authenticated worker lane";
const REPLAY_BODY: &str = "body sent again explicitly after cold restart";
const OLD_RPC: &str = "legacy-wire-cutover-fixture";
const PULL_ONLY: Duration = Duration::MAX;

type Error = Box<dyn std::error::Error>;

/// A greeting and reply require no connection ceremony or durable grant. Once
/// the mains explicitly connect, B can select and review a future worker send.
#[test]
fn deterministic_peer_first_contact_wakes_main_and_preserves_worker_routing() -> Result<(), Error> {
    let bare = |session: &str| format!("&{session}");
    let mut alice = Vec::new();
    peer(
        &mut alice,
        "wrong-target",
        "message",
        send_args(address(SESSION_B, WORKER_B), "unassigned worker"),
        true,
    );
    direct_message_turn(
        &mut alice,
        "greet",
        "greet",
        send_args(bare(SESSION_B), "hello B"),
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
        "follow-route",
        "message",
        send_args(bare(SESSION_B), "routed followup"),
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
        send_args(bare(SESSION_A), "hello A"),
        true,
    );
    peer(
        &mut bob,
        "accept",
        "session_connect",
        json!({"operation":"accept","peer":bare(SESSION_A)}),
        false,
    );
    peer(
        &mut bob,
        "route",
        "route",
        json!({"operation":"assign","purpose":"Triage incoming reports","source":address(SESSION_A,MAIN_A),"target":WORKER_B}),
        false,
    );
    release(&mut bob, "release-followup", None, false);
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
    let b = fixture(SESSION_B, scenario("direct-b", bob))?;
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
    drive(&mut first_a, MAIN_A, "wrong-target")?;
    drive(&mut first_a, MAIN_A, "greet")?;
    wait_for_turn(&mut first_b.ui, MAIN_B.parse()?, None, "hello B")?;
    drive(&mut first_a, MAIN_A, "inspect")?;
    drive(&mut first_a, MAIN_A, "offer")?;
    drive(&mut first_b, MAIN_B, "accept")?;
    drive(&mut first_b, MAIN_B, "route")?;
    drive(&mut first_a, MAIN_A, "follow-route")?;
    drive(&mut first_b, MAIN_B, "release-followup")?;
    drive(&mut first_b, MAIN_B, "local-generation")?;
    drive(&mut first_a, MAIN_A, "revoke")?;
    drive(&mut first_b, MAIN_B, "revoke")?;
    drive(&mut first_a, MAIN_A, "fresh-greeting")?;
    first_a.stop()?;
    first_b.stop()?;
    let a = snapshot(&a, SESSION_A)?;
    let b = snapshot(&b, SESSION_B)?;
    assert_receipts(&b, "hello B", MAIN_A, MAIN_B, None)?;
    assert_receipts(&b, "hello again", MAIN_A, MAIN_B, None)?;
    assert_eq!(receives(&b, "hello again").len(), 1);
    assert!(receives(&b, "unassigned worker").is_empty());
    assert_receipts(&a, "hello A", MAIN_B, MAIN_A, None)?;
    assert_eq!(sent_count(&a, "hello B"), 1);
    assert_eq!(sent_count(&b, "hello A"), 1);
    for side in ["local", "remote"] {
        assert_eq!(
            tau_proto::cbor_field(tool_result(&a, MAIN_A, "inspect")?, side),
            Some(&CborValue::Null)
        );
    }
    let routed = receives(&b, "routed followup");
    assert_eq!(routed.len(), 2);
    assert_eq!(routed[0].message_id, routed[1].message_id);
    assert!(routed.iter().any(|r| r.recipient_id.as_str() == WORKER_B
        && matches!(r.peer_review, Some(PeerMessageReview::Released { .. }))));
    Ok(())
}

fn direct_message_turn(
    actions: &mut Vec<ScenarioActionV2>,
    latest_user: &str,
    call: &str,
    arguments: Value,
    pull_only: bool,
) {
    let call_id = ToolCallId::new(call);
    actions.extend([
        ScenarioActionV2::PeerTool {
            user_text: latest_user.into(),
            call_id: call_id.clone(),
            tool: "message".into(),
            arguments,
            pull_only,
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
    drive(&mut first_a, MAIN_A, "offer")?;
    drive(&mut first_a, MAIN_A, "retry-offer")?;
    drive(&mut first_a, MAIN_A, "inspect-one-sided")?;
    drive(&mut first_a, MAIN_A, "send-one-sided")?;
    drive(&mut first_b, MAIN_B, "accept")?;
    drive(&mut first_b, MAIN_B, "retry-accept")?;
    drive(&mut first_a, MAIN_A, "assign-local-worker")?;
    drive(&mut first_b, MAIN_B, "assign-local-worker")?;
    drive(&mut first_a, MAIN_A, "wrong-authenticated-sender")?;
    drive(&mut first_a, WORKER_A, "hold-new-worker-send")?;

    // A live tool terminal follows admission, not asynchronous disk writeback.
    // Stop both writers before asserting a durable hold or absence of delivery.
    first_a.stop()?;
    first_b.stop()?;
    let a_held = snapshot(&a, SESSION_A)?;
    let b_unreached = snapshot(&b, SESSION_B)?;
    assert!(receives(&b_unreached, ONE_SIDED).is_empty());
    assert!(receives(&b_unreached, NEW_HOLD).is_empty());
    assert_eq!(receives(&a_held, NEW_HOLD).len(), 1);
    let outbound_occurrence = review_occurrence(&a_held, MAIN_A, NEW_HOLD)?;
    let outbound = outbound_occurrence.1;
    assert_eq!(outbound.recipient_id.as_str(), MAIN_A);
    assert_eq!(outbound.sender_id.as_str(), WORKER_A);
    let Some(PeerMessageReview::Outbound {
        pinned: Some(pinned),
        recipient_session_id,
        recipient: ExternalAgentMessageRecipient::Exact(target),
    }) = &outbound.peer_review
    else {
        return Err(format!("missing immutable outbound pin: {outbound:?}").into());
    };
    assert_eq!(recipient_session_id.as_str(), SESSION_B);
    assert_eq!(target.as_str(), WORKER_B);
    assert_eq!(pinned.sender, member(&a_held, WORKER_A)?);
    assert_eq!(pinned.destination.session.as_str(), SESSION_B);
    assert_eq!(pinned.destination.main, member(&b_unreached, MAIN_B)?);
    assert_eq!(pinned.selected, member(&b_unreached, WORKER_B)?);
    assert_tool_status(
        &a_held,
        WORKER_A,
        "hold-new-worker-send",
        "accepted_for_review",
    )?;
    assert_eq!(
        tau_proto::cbor_text_field(
            tool_result(&a_held, WORKER_A, "hold-new-worker-send")?,
            "remote_delivery",
        )
        .as_deref(),
        Some("not_sent"),
    );

    let mut first_a = launch(&a, runtime, SESSION_A)?;
    let first_b = launch(&b, runtime, SESSION_B)?;
    drive(&mut first_a, MAIN_A, "approve-outbound")?;
    first_b.stop()?;
    let b_held = snapshot(&b, SESSION_B)?;
    assert_eq!(receives(&b_held, NEW_HOLD).len(), 1);
    assert_receipts(
        &b_held,
        NEW_HOLD,
        WORKER_A,
        MAIN_B,
        Some(PeerMessageReview::Pending {
            intended_recipient: WORKER_B.parse()?,
        }),
    )?;
    let (inbound_ref, inbound_hold) = review_occurrence(&b_held, MAIN_B, NEW_HOLD)?;
    assert_eq!(inbound_hold.message_id, outbound.message_id);
    assert_eq!(
        inbound_hold
            .sender_session_id
            .as_ref()
            .map(SessionId::as_str),
        Some(SESSION_A)
    );
    assert_eq!(inbound_hold.message, outbound.message);

    let mut first_b = launch(&b, runtime, SESSION_B)?;
    drive(&mut first_b, MAIN_B, "approve-inbound")?;
    drive(&mut first_a, WORKER_A, "send-worker-lane")?;
    drive(&mut first_a, MAIN_A, "deny-retargeting-legacy-hold")?;
    first_b.stop()?;
    first_a.stop()?;

    let a_before = snapshot(&a, SESSION_A)?;
    let b_before = snapshot(&b, SESSION_B)?;
    assert_tool_status(
        &a_before,
        MAIN_A,
        "approve-outbound",
        "accepted_for_remote_review",
    )?;
    assert_tool_status(&b_before, MAIN_B, "approve-inbound", "delivered")?;
    assert_eq!(
        review_occurrence(&a_before, MAIN_A, NEW_HOLD)?,
        outbound_occurrence
    );
    assert_eq!(
        review_occurrence(&b_before, MAIN_B, NEW_HOLD)?,
        (inbound_ref.clone(), inbound_hold)
    );
    assert_receipts(
        &b_before,
        NEW_HOLD,
        WORKER_A,
        WORKER_B,
        Some(PeerMessageReview::Released {
            source: inbound_ref,
        }),
    )?;
    let (_, released_hold) = review_occurrence(&b_before, WORKER_B, NEW_HOLD)?;
    assert_eq!(released_hold.message_id, inbound_hold.message_id);
    assert_eq!(
        released_hold.sender_session_id,
        inbound_hold.sender_session_id
    );
    assert_eq!(released_hold.message, inbound_hold.message);
    assert_eq!(released_hold.sender_notice, inbound_hold.sender_notice);
    assert_eq!(
        released_hold.recipient_notice,
        inbound_hold.recipient_notice
    );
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
    assert!(receives(&b_before, "sender not assigned to this lane").is_empty());

    let mut second_a = launch(&a, runtime, SESSION_A)?;
    let second_b = launch(&b, runtime, SESSION_B)?;
    drive(&mut second_a, MAIN_A, "inspect-bilateral")?;
    drive(&mut second_a, WORKER_A, "send-after-cold-boot")?;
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
    assert_eq!(receives(&a_after, NEW_HOLD), receives(&a_before, NEW_HOLD));
    assert_eq!(receives(&b_after, NEW_HOLD).len(), 2);
    for owner in [MAIN_B, WORKER_B] {
        assert_eq!(
            review_occurrence(&b_after, owner, NEW_HOLD)?,
            review_occurrence(&b_before, owner, NEW_HOLD)?,
        );
    }
    assert_eq!(
        receives(&b_after, WORKER_BODY),
        receives(&b_before, WORKER_BODY)
    );
    assert_receipts(&b_after, REPLAY_BODY, WORKER_A, WORKER_B, None)?;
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
    let mut ui = connect_session_ui(&socket, &[], Some(session.clone()))?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let observed = recv_observed_before(&mut ui, deadline)?;
        if let Event::SessionReplayComplete(complete) = observed.event
            && !observed.replay
        {
            assert_eq!(complete.session_id, session);
            assert!(complete.error.is_none(), "{complete:?}");
            break;
        }
    }
    Ok(Live {
        daemon,
        session,
        ui,
    })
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
            pull_only: tool == "message",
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
        "assign-local-worker",
        "route",
        json!({"operation":"assign","purpose":"Triage incoming reports","source":bob,"target":WORKER_A}),
        false,
    );
    peer(
        &mut main,
        "wrong-authenticated-sender",
        "message",
        send_args(bob.clone(), "sender not assigned to this lane"),
        true,
    );
    release(&mut main, "approve-outbound", None, false);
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
    let mut worker = Vec::new();
    for (label, target, body, rejected) in [
        ("hold-new-worker-send", &bob, NEW_HOLD, false),
        ("send-worker-lane", &bob, WORKER_BODY, false),
        ("send-after-cold-boot", &b, REPLAY_BODY, false),
        ("send-after-revocation", &bob, "revoked worker lane", true),
    ] {
        peer(
            &mut worker,
            label,
            "message",
            send_args(target.clone(), body),
            rejected,
        );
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
        "assign-local-worker",
        "route",
        json!({"operation":"assign","purpose":"Triage incoming reports","source":address(SESSION_A, WORKER_A),"target":WORKER_B}),
        false,
    );
    release(&mut main, "approve-inbound", None, false);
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
    Ok(ScenarioV2::new(
        "peer-cutover-b",
        vec![ScenarioLaneV2 {
            ctx_id: "main".to_owned(),
            actions: main,
        }],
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

fn review_occurrence<'s>(
    snapshot: &'s DurableSessionSnapshot,
    owner: &str,
    body: &str,
) -> Result<(PeerMessageReviewReference, &'s AgentMessageReceived), Error> {
    let id: AgentId = owner.parse()?;
    let mut records = snapshot.agent_events[&id]
        .iter()
        .filter_map(|record| match &record.event {
            Event::AgentMessageReceived(received) if received.message.body() == body => {
                Some((record.seq.get(), received))
            }
            _ => None,
        });
    let (durable_event_seq, received) = records.next().ok_or("missing peer review receipt")?;
    assert!(
        records.next().is_none(),
        "duplicate peer review receipt for {owner}"
    );
    Ok((
        PeerMessageReviewReference {
            main_agent_id: id,
            durable_event_seq,
        },
        received,
    ))
}

fn member(
    snapshot: &DurableSessionSnapshot,
    agent: &str,
) -> Result<tau_proto::channel_route::RouteMember, Error> {
    let id: AgentId = agent.parse()?;
    let creation = snapshot.agent_events[&id]
        .iter()
        .find(|record| matches!(&record.event, Event::AgentStarted(_)))
        .ok_or("missing agent creation")?
        .observation_id;
    Ok(tau_proto::channel_route::RouteMember {
        agent: id,
        creation,
    })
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

fn assert_tool_status(
    snapshot: &DurableSessionSnapshot,
    agent: &str,
    call: &str,
    status: &str,
) -> Result<(), Error> {
    assert_eq!(
        tau_proto::cbor_text_field(tool_result(snapshot, agent, call)?, "status").as_deref(),
        Some(status),
        "unexpected tool status for {call}",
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
