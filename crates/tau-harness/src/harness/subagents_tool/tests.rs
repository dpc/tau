use std::collections as path_std_collections;
use std::io::{BufReader, BufWriter};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::Command;

use super::*;

/// Queue admission must retain the combined body and notice weight rather than
/// letting either configured notice bypass the existing byte bound.
#[test]
fn external_message_admission_bytes_include_both_notice_snapshots() {
    let message = tau_proto::AgentMessageReceived {
        delivery_delay: None,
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

/// Only cross-major target admission produces the caller-visible warning
/// header; compatible and same-major peers retain the existing response.
#[test]
fn external_message_protocol_warning_is_major_skew_only() {
    let local = tau_proto::ProtocolVersion::new(5, 0);
    assert_eq!(external_message_protocol_warning(None, local), None);
    assert_eq!(
        external_message_protocol_warning(Some(tau_proto::ProtocolVersion::new(5, 7)), local),
        None
    );
    assert_eq!(
        external_message_protocol_warning(Some(tau_proto::ProtocolVersion::new(4, 9)), local)
            .as_deref(),
        Some(
            "WARNING: target harness protocol 4.9 is major-incompatible with local protocol 5.0; delivery was attempted best-effort"
        )
    );
}

/// Only unrestricted lookups report missing targets explicitly. Under a
/// restrictive policy, missing and excluded targets have the same error.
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

    let request = || tau_proto::ExternalAgentMessageRequest {
        delivery_delay: None,
        request_id: "policy-diagnostic".to_owned(),
        message_id: tau_proto::AgentMessageId::parse("msg-policy-diagnostic").expect("message id"),
        capability: "test-capability".to_owned(),
        sender_session_id: tau_proto::SessionId::parse("sender-session").expect("sender session"),
        sender_id: crate::parse_agent_id("sender-agent"),
        recipient_session_id: session_id.clone(),
        recipient: tau_proto::ExternalAgentMessageRecipient::Exact(crate::parse_agent_id(
            "recipient-agent",
        )),
        kind: tau_proto::AgentMessageKind::Message,
        sender_notice: None,
        message: "must not be delivered".to_owned().into(),
    };
    let failed_message =
        |policy: &InterSessionPolicy, cancelled| match send_external_agent_message_request_inner(
            request(),
            &Arc::new(path_std_sync_atomic::AtomicBool::new(cancelled)),
            policy,
        ) {
            Ok(_) => panic!("unavailable target must not receive the message"),
            Err(failure) => {
                assert!(failure.protocol_warning.is_none());
                failure.error.tool_message()
            }
        };
    let unrestricted = InterSessionPolicy::default();
    for policy in [
        unrestricted.clone(),
        InterSessionPolicy {
            deny_project_roots: Some(vec![]),
            ..Default::default()
        },
    ] {
        assert_eq!(
            failed_message(&policy, false),
            format!("session `{session_id}` not found")
        );
    }
    let policies = [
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
    let unavailable = format!("session `{session_id}` is unavailable");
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
    let incomplete = path_crate_runtime_dir::FindHarnessForSessionError::Incomplete {
        session_id: session_id.to_string(),
    }
    .to_string();
    assert_eq!(failed_message(&unrestricted, false), incomplete);
    assert_eq!(failed_message(&unrestricted, true), incomplete);
}

/// Ensures a same-session restart under a denied project root is rejected on
/// the actual delivery connection before message bytes are submitted.
#[test]
fn external_message_rechecks_live_project_root_after_lookup() {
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
        let (stream, _) = listener.accept().expect("accept delivery connection");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("delivery read timeout");
        let reader_stream = stream.try_clone().expect("clone delivery stream");
        let mut reader = tau_proto::HarnessInputReader::new(BufReader::new(reader_stream));
        let mut writer = tau_proto::HarnessOutputWriter::new(BufWriter::new(stream));
        assert!(matches!(
            reader.read_message().expect("read delivery hello"),
            Some(tau_proto::HarnessInputMessage::Hello(_))
        ));
        std::fs::remove_file(&socket).expect("replace delivery socket");
        let _replacement = UnixListener::bind(&socket).expect("bind replacement delivery socket");
        writer
            .write_message(&tau_proto::HarnessOutputMessage::SessionAccepted(
                tau_proto::SessionAccepted {
                    session_id: server_id.clone(),
                    harness_protocol_version: Some(tau_proto::PROTOCOL_VERSION),
                },
            ))
            .expect("write delivery acceptance");
        writer.flush().expect("flush delivery acceptance");
        assert!(
            reader
                .read_message()
                .expect("read post-policy connection state")
                .is_none(),
            "changed live socket must close before external message submission"
        );
    });
    let policy = tau_config::inter_session_policy::InterSessionPolicy {
        review_direct_messages: true,
        outgoing_notice: None,
        incoming_notice: None,
        allow_project_roots: Some(vec![
            tau_config::inter_session_policy::ProjectRootGlob::new("/srv/allowed".to_owned())
                .expect("allowed project-root glob"),
        ]),
        deny_project_roots: None,
    };
    let request = tau_proto::ExternalAgentMessageRequest {
        delivery_delay: None,
        request_id: "restart-policy".to_owned(),
        message_id: tau_proto::AgentMessageId::parse("msg-restart-policy").expect("message id"),
        capability: "restart-capability".to_owned(),
        sender_session_id: tau_proto::SessionId::parse("sender-session").expect("sender session"),
        sender_id: crate::parse_agent_id("sender-agent"),
        recipient_session_id: session_id,
        recipient: tau_proto::ExternalAgentMessageRecipient::Exact(crate::parse_agent_id(
            "recipient-agent",
        )),
        kind: tau_proto::AgentMessageKind::Message,
        sender_notice: None,
        message: "must not be delivered".to_owned().into(),
    };

    let failure = match send_external_agent_message_request_inner(
        request,
        &Arc::new(path_std_sync_atomic::AtomicBool::new(false)),
        &policy,
    ) {
        Ok(_) => panic!("denied restarted target must not receive the message"),
        Err(failure) => failure,
    };

    assert!(matches!(
        failure.error,
        ExternalMessageDeliveryError::Local(message)
            if message == "session `restarted-target` is unavailable"
    ));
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
    let outbound = (0..MAX_OUTBOUND_PEER_IO_JOBS)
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

/// Isolated runtime lookup leases reject the seventeenth stalled operation and
/// restore capacity after every retained worker exits.
#[test]
fn runtime_lookup_admission_is_non_queued_and_recovers() {
    let permits = (0..MAX_OUTBOUND_PEER_IO_JOBS)
        .map(|_| RuntimeLookupPermit::try_acquire().expect("runtime lookup slot"))
        .collect::<Vec<_>>();
    assert!(RuntimeLookupPermit::try_acquire().is_none());
    drop(permits);
    assert!(RuntimeLookupPermit::try_acquire().is_some());
}

#[test]
fn message_tool_schema_requires_recipient_and_message() {
    let spec = message_tool_spec();
    let parameters = spec.parameters.expect("parameters");
    assert_eq!(
        parameters["required"],
        serde_json::json!(["recipient_id", "message"])
    );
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
        Err("`message` is required".to_owned())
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
