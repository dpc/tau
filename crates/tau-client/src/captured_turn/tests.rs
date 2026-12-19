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
    let audio = tau_proto::AudioReference {
        blob: tau_proto::BlobDescriptor::from_bytes(
            b"OggS...",
            tau_proto::BlobIdentity::anonymous(),
        )
        .expect("descriptor"),
    };
    let versions = [
        None,
        Some(ProtocolVersion::new(29, 8)),
        Some(ProtocolVersion::new(29, 59)),
        Some(ProtocolVersion::new(29, 60)),
        Some(tau_proto::PROTOCOL_VERSION),
    ];
    for version in versions {
        handle
            .submit_captured_turn_with_audio_detached(
                version,
                id.clone(),
                None,
                None,
                "ordinary".into(),
                split.clone(),
                Some(audio.clone()),
            )
            .expect("capture");
        handle
            .submit_data_with_audio_detached(
                version,
                id.clone(),
                None,
                None,
                "ordinary".into(),
                Some(audio.clone()),
            )
            .expect("data");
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
    for version in versions {
        for captured in [true, false] {
            let Some(HarnessInputMessage::Emit(emit)) = reader.read_message().expect("frame")
            else {
                panic!("expected one emit")
            };
            let Event::ExtInternalPromptSubmitRequest(request) = *emit.event else {
                panic!("expected a prompt")
            };
            let mut content = request.content;
            assert_eq!(
                content.audio(),
                version
                    .filter(|v| *v >= ProtocolVersion::new(29, 60))
                    .map(|_| &audio)
            );
            content.clear_audio();
            assert_eq!(
                content,
                if captured && version.is_some_and(|v| v >= ProtocolVersion::new(29, 9)) {
                    InternalPromptContent::CapturedTurn(
                        CapturedTurn::new("ordinary".into(), split.clone()).expect("turn"),
                    )
                } else {
                    InternalPromptContent::Data("ordinary".into())
                }
            );
        }
    }
    assert!(reader.read_message().expect("valid fixture").is_none());
}
