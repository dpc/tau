use super::*;

/// Block the ACK callback to simulate stderr backpressure and observe socket
/// EOF.
#[test]
fn cli_message_timeout_closes_reply_socket_before_ack_output_finishes() {
    use std::os::unix::net::UnixStream;

    let (caller, mut harness) = UnixStream::pair().expect("test socket");
    caller
        .set_read_timeout(Some(Duration::from_millis(400)))
        .expect("bounded response read");
    harness
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("bounded disconnect observation");
    tau_proto::HarnessOutputWriter::new(&mut harness)
        .write_message(&HarnessOutputMessage::CliMessageResult(
            tau_proto::CliMessageResult::Delivered {
                message_id: "cli-test".parse().expect("message id"),
                recipient_id: "agent".parse().expect("recipient"),
            },
        ))
        .expect("send delivery ACK");

    let (ack_started, started) = mpsc::channel();
    let (unblock, ack_blocked) = mpsc::channel::<()>();
    let client = std::thread::spawn(move || {
        finish_response(
            crate::ui_client::UiInputReader::new(Box::new(caller)),
            Some(Instant::now() + Duration::from_millis(250)),
            move |_| {
                ack_started.send(()).expect("observe ACK output");
                let _ = ack_blocked.recv();
                Ok(())
            },
        )
    });
    let observed_ack = started.recv_timeout(Duration::from_secs(2));
    let socket_read = harness.read(&mut [0]);
    drop(unblock);
    let result = client.join().expect("client returned");
    observed_ack.expect("ACK output started");
    assert_eq!(
        socket_read.expect("socket closed while ACK output blocked"),
        0
    );
    assert!(
        result
            .expect_err("deadline elapsed")
            .to_string()
            .contains("timed out waiting for final response")
    );
}

/// All supported explicit sigil combinations must resolve identically, with
/// no discovery or accidental local interpretation of a qualified address.
#[test]
fn cli_message_recipient_forms_preserve_tool_addressing() {
    for recipient in [
        "session/agent",
        "&session/agent",
        "session/@agent",
        "&session/@agent",
    ] {
        assert_eq!(
            resolve_recipient(recipient).expect("address"),
            (
                "session".parse().expect("session"),
                ExternalAgentMessageRecipient::Exact("agent".parse().expect("agent")),
            )
        );
    }
    assert_eq!(
        resolve_recipient("&session").expect("session address"),
        (
            "session".parse().expect("session"),
            ExternalAgentMessageRecipient::BareEntrypoint,
        )
    );
    for recipient in [
        "user",
        "&",
        "/agent",
        "&session/",
        "session/agent/extra",
        "!cli-unowned",
    ] {
        assert!(resolve_recipient(recipient).is_err(), "{recipient}");
    }
}

/// Discovery never guesses among duplicates or silently routes a missing agent.
#[test]
fn cli_message_requires_unique_discovered_owner() {
    assert!(unique_owner(Vec::new()).is_err());
    let session: SessionId = "session".parse().expect("session");
    assert_eq!(
        unique_owner(vec![session.clone()]).expect("unique"),
        session
    );
    assert!(unique_owner(vec![session, "other".parse().expect("session")]).is_err());
}

/// Corrections are ordered progress, not terminal replies or stdout text.
#[test]
fn cli_message_corrections_precede_exact_final_response() {
    use std::os::unix::net::UnixStream;

    use tau_proto::CliMessageResult::*;

    let (caller, harness) = UnixStream::pair().expect("test socket");
    let mut writer = tau_proto::HarnessOutputWriter::new(harness);
    for result in [
        Delivered {
            message_id: "cli-test".parse().expect("message id"),
            recipient_id: "agent".parse().expect("recipient"),
        },
        CorrectionRequested { correction: 1 },
        CorrectionRequested { correction: 2 },
        Response {
            message: " 42\n".into(),
        },
    ] {
        writer
            .write_message(&HarnessOutputMessage::CliMessageResult(result))
            .expect("send result");
    }
    drop(writer);
    let (tx, rx) = mpsc::channel();
    let answer = finish_response(
        crate::ui_client::UiInputReader::new(Box::new(caller)),
        Some(Instant::now() + Duration::from_secs(2)),
        move |progress| {
            tx.send(progress).expect("progress");
            Ok(())
        },
    )
    .expect("completed reply");
    assert_eq!(answer.as_deref(), Some(" 42\n"));
    assert_eq!(
        rx.into_iter().collect::<Vec<_>>(),
        [
            Progress::MessageDelivered,
            Progress::CorrectionRequested(1),
            Progress::CorrectionRequested(2),
        ]
    );
}
