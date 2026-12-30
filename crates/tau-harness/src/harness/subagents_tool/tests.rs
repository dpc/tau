use std::collections as path_std_collections;
use std::io::{BufReader, BufWriter};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::Command;

use super::super::peer_access;
use super::*;

/// Queue admission must retain the combined body and notice weight rather than
/// letting either configured notice bypass the existing byte bound.
#[test]
fn external_message_admission_bytes_include_both_notice_snapshots() {
    let message = tau_proto::AgentMessageReceived {
        delivery_delay: None,
        peer_address: None,
        intended_recipient: None,
        route_request: None,
        peer_review: None,
        message_id: tau_proto::AgentMessageId::parse("notice-weight").expect("message id"),
        sender_id: tau_proto::AgentId::parse("sender").expect("agent id"),
        sender_session_id: Some(tau_proto::SessionId::parse("sender-session").expect("session id")),
        cli_origin: None,
        recipient_id: tau_proto::AgentId::parse("recipient").expect("agent id"),
        kind: tau_proto::AgentMessageKind::Message,
        watch_provider_status: None,
        watch_work_status: None,
        watch_long_wait: None,
        watch_lifecycle: None,
        sender_notice: Some(
            tau_proto::InterSessionNotice::new("sender".to_owned()).expect("valid notice"),
        ),
        recipient_notice: Some(
            tau_proto::InterSessionNotice::new("recipient".to_owned()).expect("valid notice"),
        ),
        message: "body".to_owned().into(),
    };

    assert_eq!(
        external_agent_message_admission_bytes(&message),
        "body".len() + "sender".len() + "recipient".len()
    );
}

/// Query the production content-free discovery path. Even the probe must not
/// reach a peer excluded by current policy.
fn probe_failure(
    session: &tau_proto::SessionId,
    policy: &tau_config::inter_session_policy::InterSessionPolicy,
    canceled: bool,
) -> &'static str {
    use tau_proto::channel_route::RouteMember;
    use tau_proto::peer_consent::{PeerConsentProbe, PeerEndpoint};

    use super::super::peer_consent_io;
    peer_consent_io::query(
        session,
        PeerConsentProbe {
            directions: None,
            worker: None,
            request: tau_proto::ObservationId::random(),
            lane: None,
            counterparty: PeerEndpoint {
                session: "sender-session".parse().expect("id"),
                main: RouteMember {
                    agent: crate::parse_agent_id("main"),
                    creation: tau_proto::ObservationId::random(),
                },
            },
        },
        &peer_access::Access::fixture(policy.clone()),
        &Arc::new(path_std_sync_atomic::AtomicBool::new(canceled)),
    )
    .expect_err("target must be unavailable")
}

/// Missing and excluded targets have the same content-free outcome.
#[test]
fn external_message_missing_and_denied_targets_are_indistinguishable() {
    // The lookup runs on its own worker thread, so isolate the process runtime
    // rather than relying on a calling-thread-only runtime override.
    const CHILD: &str = "TAU_TEST_POLICY_DIAGNOSTIC_CHILD";
    if std::env::var_os(CHILD).is_none() {
        // Keep the full hashed Unix socket pathname below sockaddr_un's limit,
        // including when Nix sets TMPDIR to the longer /build directory.
        let runtime = tempfile::Builder::new()
            .prefix("t")
            .tempdir_in("/tmp")
            .expect("isolated bounded runtime");
        let output = Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "harness::subagents_tool::tests::external_message_missing_and_denied_targets_are_indistinguishable",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("XDG_RUNTIME_DIR", runtime.path())
            .output()
            .expect("run isolated diagnostic test");
        assert!(
            output.status.success(),
            "isolated diagnostic test failed: {output:?}"
        );
        return;
    }
    let root = tempfile::Builder::new()
        .prefix("policy-diagnostic-")
        .tempdir()
        .expect("private project root");
    let session_id = tau_proto::SessionId::parse(format!(
        "policy-diagnostic-{}",
        root.path()
            .file_name()
            .expect("unique root name")
            .to_string_lossy()
    ))
    .expect("unique session id");
    use tau_config::inter_session_policy::{InterSessionPolicy, ProjectRootGlob};

    let failed_message =
        |policy: &InterSessionPolicy, canceled| probe_failure(&session_id, policy, canceled);
    let unrestricted = InterSessionPolicy {
        allow_project_roots: Some(vec![ProjectRootGlob::new("/**".into()).expect("all roots")]),
        ..Default::default()
    };
    for policy in [
        unrestricted.clone(),
        InterSessionPolicy {
            deny_project_roots: Some(vec![]),
            ..Default::default()
        },
    ] {
        assert_eq!(failed_message(&policy, false), "peer unavailable");
    }
    let policies = [
        InterSessionPolicy::default(),
        InterSessionPolicy {
            allow_project_roots: Some(vec![]),
            ..Default::default()
        },
        InterSessionPolicy {
            allow_project_roots: Some(vec![
                ProjectRootGlob::new("/srv/allowed".to_owned()).expect("allow glob"),
            ]),
            ..Default::default()
        },
        InterSessionPolicy {
            deny_project_roots: Some(vec![
                ProjectRootGlob::new("/**".to_owned()).expect("deny glob"),
            ]),
            ..Default::default()
        },
    ];
    let unavailable = "peer unavailable";
    for policy in &policies {
        assert_eq!(failed_message(policy, false), unavailable);
    }

    // Only this test's fresh exact session claim is inspected; no live daemon
    // participates, and the denied root must be filtered before any connection.
    let mut claim = crate::runtime_dir::claim_session(root.path(), &session_id)
        .expect("claim synthetic target");
    claim
        .reclaim_stale_socket()
        .expect("reclaim synthetic socket");
    let listener = UnixListener::bind(claim.socket_path()).expect("bind synthetic target");
    listener
        .set_nonblocking(true)
        .expect("nonblocking listener");
    claim.publish(true).expect("publish synthetic target");
    for policy in &policies {
        assert_eq!(failed_message(policy, false), unavailable);
    }
    assert!(matches!(
        listener.accept(),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
    ));

    // A published claim with no listening socket is an incomplete lookup, as
    // is cancellation, not a confirmed absence or policy denial.
    drop(listener);
    assert_eq!(failed_message(&unrestricted, false), unavailable);
    assert_eq!(failed_message(&unrestricted, true), unavailable);
}

/// A consent query must stop after exact admission if the socket pathname
/// no longer names the endpoint captured during lookup.
#[test]
fn peer_consent_query_rejects_socket_replaced_after_lookup() {
    use std::io::ErrorKind;

    let root = tempfile::TempDir::new().expect("runtime root");
    let stem = root.path().join("restarted-target");
    let socket = crate::runtime_dir::socket_path(&stem);
    let listener = UnixListener::bind(&socket).expect("bind restarted target");
    let session_id = tau_proto::SessionId::parse("restarted-target").expect("session id");
    let _registration = crate::runtime_dir::register_test_permitted_session_harness(
        session_id.as_str(),
        stem,
        PathBuf::from("/srv/allowed"),
    );
    let server_id = session_id.clone();
    let server = std::thread::spawn(move || {
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let deadline = Instant::now() + Duration::from_secs(5);
        let stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "no consent query connection");
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("accept consent query connection: {error}"),
            }
        };
        stream.set_nonblocking(false).expect("blocking stream");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("consent query read timeout");
        let reader_stream = stream.try_clone().expect("clone consent query stream");
        let mut reader = tau_proto::HarnessInputReader::new(BufReader::new(reader_stream));
        let mut writer = tau_proto::HarnessOutputWriter::new(BufWriter::new(stream));
        assert!(matches!(
            reader.read_message().expect("read consent query hello"),
            Some(tau_proto::HarnessInputMessage::Hello(hello))
                if hello.expected_session_id.as_ref() == Some(&server_id)
        ));
        std::fs::rename(&socket, socket.with_extension("old")).expect("retain old socket inode");
        let _replacement = UnixListener::bind(&socket).expect("bind replacement consent socket");
        writer
            .write_message(&tau_proto::HarnessOutputMessage::SessionAccepted(
                tau_proto::SessionAccepted {
                    session_id: server_id.clone(),
                    harness_protocol_version: Some(tau_proto::PROTOCOL_VERSION),
                },
            ))
            .expect("write consent query acceptance");
        writer.flush().expect("flush consent query acceptance");
        assert!(
            reader
                .read_message()
                .expect("read post-policy connection state")
                .is_none(),
            "changed live socket must close before sending the consent probe"
        );
    });
    let policy = tau_config::inter_session_policy::InterSessionPolicy {
        permissions: Default::default(),
        review_direct_messages: true,
        outgoing_notice: None,
        incoming_notice: None,
        allow_project_roots: Some(vec![
            tau_config::inter_session_policy::ProjectRootGlob::new("/srv/allowed".to_owned())
                .expect("allowed project-root glob"),
        ]),
        deny_project_roots: None,
    };
    assert_eq!(
        probe_failure(&session_id, &policy, false),
        "peer unavailable"
    );
    server.join().expect("restarted target server");
}

/// A terminal-incomplete provider snapshot is final for its exact prompt and
/// cannot be replaced by a later retry, error, or blocked observation.
#[test]
fn terminal_incomplete_watch_state_is_sticky() {
    let status = |state| tau_proto::AgentWatchProviderStatusNotification {
        session_id: tau_proto::SessionId::parse("session").expect("session id"),
        subscription_id: String::new(),
        turn_generation: tau_proto::AgentOuterTurnGeneration::from_raw(7),
        agent_prompt_id: tau_proto::AgentPromptId::parse("ap-length").expect("prompt id"),
        state,
        initial: false,
    };
    let terminal = status(tau_proto::AgentWatchProviderState::TerminalIncomplete {
        category: tau_proto::AgentWatchProviderCategory::OutputLength,
        attempt: 3,
    });
    for later in [
        tau_proto::AgentWatchProviderState::Retrying {
            category: tau_proto::AgentWatchProviderCategory::Transport,
            attempt: 4,
            next_retry_delay_secs: 1,
        },
        tau_proto::AgentWatchProviderState::TerminalError {
            failure_kind: tau_proto::ProviderFailureKind::Unknown,
            attempt: 4,
        },
        tau_proto::AgentWatchProviderState::Blocked {
            category: tau_proto::AgentWatchProviderCategory::Compaction,
        },
    ] {
        assert!(provider_status_update_is_stale(&terminal, &status(later)));
    }
}

/// Peer I/O admission rejects excess work before spawning another worker and
/// releases every process-wide slot when the admitted jobs finish.
#[test]
fn peer_io_admission_is_non_queued_and_bounded() {
    let outbound = (0..32)
        .map(|_| PeerIoPermit::outbound().expect("outbound slot"))
        .collect::<Vec<_>>();
    assert!(PeerIoPermit::outbound().is_none());
    drop(outbound);
    assert!(PeerIoPermit::outbound().is_some());

    let connection = tau_proto::ConnectionId::parse("bounded-peer")
        .expect("test connection id must satisfy the identifier grammar");
    let inbound = (0..MAX_INBOUND_PEER_AUTH_JOBS_PER_CONNECTION)
        .map(|_| PeerIoPermit::inbound(connection.clone()).expect("inbound slot"))
        .collect::<Vec<_>>();
    assert!(PeerIoPermit::inbound(connection).is_none());
    drop(inbound);
}

/// Isolated runtime lookup leases reject the 33rd stalled operation and
/// restore capacity after every retained worker exits.
#[test]
fn runtime_lookup_admission_is_non_queued_and_recovers() {
    let permits = (0..32)
        .map(|_| RuntimeLookupPermit::try_acquire().expect("runtime lookup slot"))
        .collect::<Vec<_>>();
    assert!(RuntimeLookupPermit::try_acquire().is_none());
    drop(permits);
    assert!(RuntimeLookupPermit::try_acquire().is_some());
}

#[test]
fn message_args_require_non_empty_recipient_and_message() {
    let ok = CborValue::Map(vec![
        (
            CborValue::Text("recipient_id".to_owned()),
            CborValue::Text("agent-a".to_owned()),
        ),
        (
            CborValue::Text("message".to_owned()),
            CborValue::Text("hello".to_owned()),
        ),
    ]);
    let parsed = parse_message_args(&ok).expect("valid message args");
    assert_eq!(parsed.recipient_id, "agent-a");
    assert_eq!(parsed.message, "hello");

    let missing = CborValue::Map(vec![(
        CborValue::Text("recipient_id".to_owned()),
        CborValue::Text("agent-a".to_owned()),
    )]);
    assert_eq!(
        parse_message_args(&missing),
        Err("text or attachments required".to_owned())
    );

    let empty = CborValue::Map(vec![
        (
            CborValue::Text("recipient_id".to_owned()),
            CborValue::Text(" ".to_owned()),
        ),
        (
            CborValue::Text("message".to_owned()),
            CborValue::Text("hello".to_owned()),
        ),
    ]);
    assert_eq!(
        parse_message_args(&empty),
        Err("`recipient_id` must not be empty".to_owned())
    );
}

/// Ensures sent/received agent-message events can be correlated uniquely even
/// when one sender emits multiple messages with the same timestamp.
#[test]
fn generated_agent_message_ids_are_unique_for_same_sender_and_timestamp() {
    let mut seen = path_std_collections::HashSet::new();
    let sender_id = crate::parse_agent_id("agent-test");
    let timestamp = tau_proto::UnixMicros::new(42);

    for sequence in 1..=1000 {
        let id = build_agent_message_id(&sender_id, timestamp, sequence);
        assert!(seen.insert(id), "message id must be unique");
    }
}

/// The largest producer inputs remain below the validated message-ID cap and
/// preserve the complete sender/timestamp/sequence representation.
#[test]
fn generated_agent_message_id_accepts_maximum_producer_inputs() {
    let sender = crate::parse_agent_id("a".repeat(tau_proto::AGENT_ID_MAX_LEN));
    let id = build_agent_message_id(&sender, tau_proto::UnixMicros::new(u64::MAX), u64::MAX);

    assert_eq!(
        id.as_str(),
        format!("msg-{}-{}-{}", sender.as_str(), u64::MAX, u64::MAX)
    );
    assert!(id.as_str().len() <= tau_proto::SESSION_SCOPED_ID_MAX_LEN);
}
