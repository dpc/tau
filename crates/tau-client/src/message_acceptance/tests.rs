use std::io::Cursor;
use std::num::NonZeroU64;

use super::*;

/// The SDK reuses the ordinary writer and returns unique correlations without
/// feature negotiation or a second receive loop.
#[test]
fn pending_requests_share_the_ready_writer() {
    let (sender, receiver) = crate::writer_thread::writer_channel();
    let handle = ClientHandle::new(sender);
    let writer = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        crate::writer_thread::run_writer(&mut bytes, receiver).expect("writer");
        bytes
    });
    handle.send_ready(None).expect("ready");
    let client = MessageAcceptanceClient::new(handle.clone());
    let session: SessionId = "session".parse().expect("session");
    let agent: tau_proto::AgentId = "agent".parse().expect("agent");
    let first = client
        .start_pending_request(session.clone(), agent.clone())
        .expect("query");
    let second = client
        .start_pending_request(session.clone(), agent.clone())
        .expect("query");
    assert_ne!(first, second);
    handle.shutdown().expect("shutdown");
    let mut reader =
        tau_proto::HarnessInputReader::new(Cursor::new(writer.join().expect("writer")));
    assert!(matches!(
        reader.read_message().expect("ready"),
        Some(HarnessInputMessage::Ready(_))
    ));
    for request_id in [first, second] {
        assert_eq!(
            reader.read_message().expect("query"),
            Some(HarnessInputMessage::MessagePendingRequest(
                tau_proto::MessagePendingRequest {
                    request_id,
                    session_id: session.clone(),
                    agent_id: agent.clone()
                }
            ))
        );
    }
    assert!(reader.read_message().expect("EOF").is_none());
}

/// Both entry points enforce version support before enqueueing. Supported
/// callers share correlation and emit distinct policies through one wire API.
#[test]
fn acceptance_modes_are_gated_before_transport_and_preserved_on_wire() {
    let (sender, receiver) = crate::writer_thread::writer_channel();
    let handle = ClientHandle::new(sender);
    let writer = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        crate::writer_thread::run_writer(&mut bytes, receiver).expect("writer");
        bytes
    });
    handle.send_ready(None).expect("ready");
    let client = MessageAcceptanceClient::new(handle.clone());
    let session: SessionId = "session".parse().expect("session");
    let report = MessageDelivered::new(
        RawMessagePublisherId::new("bridge"),
        tau_proto::MessageAgentTarget::new("agent"),
        tau_proto::MessageFactId::new("message"),
        tau_proto::MessageParty {
            stable_id: "sender".to_owned(),
            display_name: None,
            sender_auth: None,
            sender_trust: None,
        },
        None,
        "body",
    );
    for version in [
        None,
        Some(ProtocolVersion::new(23, 1)),
        Some(ProtocolVersion::new(
            tau_proto::PROTOCOL_VERSION.major + 1,
            0,
        )),
    ] {
        assert!(
            client
                .start_request(session.clone(), report.clone(), version)
                .is_err()
        );
        assert!(
            client
                .start_existing_request(session.clone(), report.clone(), version)
                .is_err()
        );
    }
    let first = client
        .start_request(
            session.clone(),
            report.clone(),
            Some(ProtocolVersion::new(23, 2)),
        )
        .expect("admit new");
    let mut noticed = report;
    noticed.incoming_notice = Some(
        tau_proto::MessageIncomingNotice::new("endpoint".to_owned(), "local guidance".to_owned())
            .expect("notice"),
    );
    assert!(
        client
            .start_request(
                session.clone(),
                noticed.clone(),
                Some(ProtocolVersion::new(23, 2))
            )
            .is_err()
    );
    assert!(
        client
            .start_existing_request(
                session.clone(),
                noticed.clone(),
                Some(ProtocolVersion::new(23, 2))
            )
            .is_err()
    );
    let second = client
        .start_existing_request(
            session.clone(),
            noticed.clone(),
            Some(ProtocolVersion::new(23, 3)),
        )
        .expect("existing only");
    noticed.connection_id = NonZeroU64::new(7);
    for rich_notice in [false, true] {
        let mut rich = noticed.clone();
        if rich_notice {
            rich.incoming_notice = Some(
                tau_proto::MessageIncomingNotice::from_notice(
                    "scope".to_owned(),
                    tau_proto::ContextNotice::builder("guidance")
                        .role(tau_proto::NoticeRole::parse("future-purpose").expect("role"))
                        .build()
                        .expect("notice"),
                )
                .expect("attachment"),
            );
        } else {
            rich.attributes.insert("task", "work").expect("attribute");
        }
        for version in [ProtocolVersion::new(23, 99), ProtocolVersion::new(24, 0)] {
            assert!(
                client
                    .start_request(session.clone(), rich.clone(), Some(version))
                    .is_err()
            );
            assert!(
                client
                    .start_existing_request(session.clone(), rich.clone(), Some(version))
                    .is_err()
            );
        }
    }
    for minor in [2, 3] {
        let version = Some(ProtocolVersion::new(23, minor));
        assert!(
            client
                .start_request(session.clone(), noticed.clone(), version)
                .is_err()
        );
        assert!(
            client
                .start_existing_request(session.clone(), noticed.clone(), version)
                .is_err()
        );
    }
    noticed
        .attributes
        .insert("task", "work")
        .expect("attribute");
    let third = client
        .start_request(session, noticed, Some(tau_proto::PROTOCOL_VERSION))
        .expect("connection display");
    assert_ne!(first, second);
    handle.shutdown().expect("shutdown");
    let mut reader =
        tau_proto::HarnessInputReader::new(Cursor::new(writer.join().expect("writer")));
    assert!(matches!(
        reader.read_message().expect("ready"),
        Some(HarnessInputMessage::Ready(_))
    ));
    for (request_id, mode) in [
        (first, MessageAcceptanceMode::AcceptNew),
        (second, MessageAcceptanceMode::ExistingOnly),
        (third, MessageAcceptanceMode::AcceptNew),
    ] {
        let Some(HarnessInputMessage::MessageAcceptanceRequest(request)) =
            reader.read_message().expect("request")
        else {
            panic!("directed acceptance");
        };
        assert_eq!(request.request_id, request_id);
        assert_eq!(request.mode, mode);
        if request.report.connection_id.is_some() {
            assert_eq!(
                request.report.attributes.iter().collect::<Vec<_>>(),
                vec![("task", "work")]
            );
        }
        assert_eq!(
            request.report.incoming_notice.is_some(),
            request.report.connection_id.is_some() || mode == MessageAcceptanceMode::ExistingOnly
        );
    }
    assert!(reader.read_message().expect("end").is_none());
}

/// Unknown and older peers must never receive an unsupported request shape.
#[test]
fn unsupported_versions_fail_closed() {
    for version in [
        None,
        Some(ProtocolVersion::new(23, 1)),
        Some(ProtocolVersion::new(22, 99)),
        Some(ProtocolVersion::new(
            tau_proto::PROTOCOL_VERSION.major + 1,
            0,
        )),
    ] {
        assert!(validate_version(version).is_err());
    }
    assert!(validate_version(Some(ProtocolVersion::new(23, 2))).is_ok());
    assert!(validate_version(Some(ProtocolVersion::new(23, 3))).is_ok());
    assert!(validate_version(Some(ProtocolVersion::new(24, 0))).is_ok());
    assert!(validate_version(Some(ProtocolVersion::new(25, 0))).is_ok());
    assert!(validate_version(Some(ProtocolVersion::new(26, 0))).is_ok());
    assert!(validate_version(Some(ProtocolVersion::new(27, 0))).is_ok());
    assert!(validate_version(Some(ProtocolVersion::new(28, 0))).is_ok());
    assert!(validate_version(Some(tau_proto::PROTOCOL_VERSION)).is_ok());
}
