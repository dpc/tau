use std::io::Cursor;

use tau_proto::HarnessInputMessage;

use super::*;

#[test]
fn captured_turn_selects_one_compatible_frame_before_sending() {
    let (sender, receiver) = crate::writer_thread::writer_channel();
    let handle = ClientHandle::new(sender);
    let writer = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        crate::writer_thread::run_writer(&mut bytes, receiver).expect("writer");
        bytes
    });
    handle.send_ready(None).expect("valid fixture");
    let id = AgentId::parse("target").expect("valid fixture");
    let split = vec![ContextMessage::from("A"), "B".into()];
    let send = |version, parts| {
        handle.submit_captured_turn_detached(
            version,
            id.clone(),
            Some("capture".into()),
            Some(Duration::ZERO),
            "ordinary".into(),
            parts,
        )
    };
    let supported = Some(ProtocolVersion::new(29, 9));
    assert!(send(supported, vec![]).is_err());
    for version in [None, Some(ProtocolVersion::new(29, 8)), supported] {
        send(version, split.clone()).expect("valid fixture");
    }
    handle.shutdown().expect("valid fixture");
    let mut reader =
        tau_proto::HarnessInputReader::new(Cursor::new(writer.join().expect("valid fixture")));
    assert!(matches!(
        reader.read_message().expect("valid fixture"),
        Some(HarnessInputMessage::Ready(_))
    ));
    for supported in [false, false, true] {
        let expected = if supported {
            InternalPromptContent::CapturedTurn(
                CapturedTurn::new("ordinary".into(), split.clone()).expect("valid fixture"),
            )
        } else {
            InternalPromptContent::Data("ordinary".into())
        };
        assert_eq!(
            reader.read_message().expect("valid fixture"),
            Some(HarnessInputMessage::emit_transient(
                Event::ExtInternalPromptSubmitRequest(ExtInternalPromptSubmitRequest {
                    agent_id: id.clone(),
                    ctx_id: Some("capture".into()),
                    delivery_delay: Some(Duration::ZERO),
                    activation_kind: None,
                    content: expected
                })
            ))
        );
    }
    assert!(reader.read_message().expect("valid fixture").is_none());
}
