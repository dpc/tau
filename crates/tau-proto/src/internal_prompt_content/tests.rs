use super::*;
use crate::{CapturedTurn, ContextMessage, ContextNotice};

/// Decode current CBOR with the actual 29.8 adjacent-tagged schema.
#[test]
fn captured_turn_roundtrips_with_an_unsplit_legacy_view() {
    #[derive(Deserialize, Debug, PartialEq)]
    #[serde(tag = "kind", content = "content", rename_all = "snake_case")]
    enum Legacy {
        Notice(ContextNotice),
        Data(ContextMessage),
    }
    let fallback = ContextMessage::from("ordinary")
        .custom_attribute("voice", "mixed")
        .expect("valid fixture");
    let turn = InternalPromptContent::CapturedTurn(
        CapturedTurn::new(fallback.clone(), vec!["A".into(), "B".into()]).expect("valid fixture"),
    );
    let turn = turn
        .with_audio(crate::AudioReference {
            blob: crate::BlobDescriptor::from_bytes(b"OggS...", crate::BlobIdentity::anonymous())
                .expect("clip"),
        })
        .expect("bounded");
    let bytes = crate::encode_message_to_vec(&turn).expect("valid fixture");
    assert_eq!(
        crate::decode_message_from_slice::<Legacy>(&bytes).expect("valid fixture"),
        Legacy::Data(fallback)
    );
    assert_eq!(
        crate::decode_message_from_slice::<InternalPromptContent>(&bytes).expect("valid fixture"),
        turn
    );
}

#[test]
fn captured_turn_checks_wire_limits_including_fallback_and_metadata() {
    let decode = |parts: Vec<ContextMessage>, fallback: &str| {
        serde_json::from_value::<InternalPromptContent>(
            serde_json::json!({"kind":"data", "content":fallback, "captured_turn":{"parts":parts}}),
        )
    };
    let parts = vec![ContextMessage::from("a"); CapturedTurn::MAX_PARTS];
    let fallback = "x".repeat(CapturedTurn::MAX_CONTENT_BYTES - CapturedTurn::MAX_PARTS);
    assert!(decode(parts.clone(), &fallback).is_ok());
    assert!(decode(parts.clone(), &(fallback.clone() + "x")).is_err());
    let mut rich = parts;
    rich[0] = ContextMessage::from("a")
        .custom_attribute("voice", "A")
        .expect("valid fixture");
    assert!(decode(rich, &fallback).is_err());
    for count in [0, 1, CapturedTurn::MAX_PARTS + 1] {
        assert!(decode(vec!["".into(); count], "original").is_err());
    }
}

#[test]
fn prompt_audio_rejects_empty_or_oversized_descriptors() {
    let mut blob = crate::BlobDescriptor::from_bytes(b"OggS...", crate::BlobIdentity::anonymous())
        .expect("clip");
    let turn = CapturedTurn::new("text".into(), vec!["A".into(), "B".into()])
        .expect("valid captured turn");
    for size in [0, 8 * 1024 * 1024 + 1] {
        blob.size = crate::BlobSize::new(size).expect("valid blob size");
        let audio = Box::new(crate::AudioReference { blob: blob.clone() });
        for content in [
            InternalPromptContent::DataWithAudio("text".into(), audio.clone()),
            InternalPromptContent::CapturedTurnWithAudio(turn.clone(), audio),
        ] {
            assert!(
                crate::encode_message_to_vec(&content).is_err(),
                "size {size}"
            );
        }
        assert!(
            serde_json::from_value::<InternalPromptContent>(
                serde_json::json!({"kind":"data","content":"text","audio":{"blob":blob}})
            )
            .is_err()
        );
    }
}

/// Empty plain Data would lose its zero-length authority span at projection.
#[test]
fn prompt_audio_requires_a_rendered_transcript() {
    let audio = crate::AudioReference {
        blob: crate::BlobDescriptor::from_bytes(b"OggS...", crate::BlobIdentity::anonymous())
            .expect("clip"),
    };
    let transcript = InternalPromptContent::Data("".into());
    assert!(crate::encode_message_to_vec(&transcript).is_ok());
    assert!(transcript.with_audio(audio.clone()).is_err());
    let invalid = InternalPromptContent::DataWithAudio("".into(), Box::new(audio.clone()));
    assert!(crate::encode_message_to_vec(&invalid).is_err());
    assert!(
        serde_json::from_value::<InternalPromptContent>(
            serde_json::json!({"kind":"data","content":"","audio":audio})
        )
        .is_err()
    );
}

#[test]
fn data_with_audio_roundtrips_plain_and_rich_transcripts() {
    let rich = ContextMessage::from("")
        .custom_attribute("voice", "A")
        .expect("valid metadata");
    let blob = crate::BlobDescriptor::from_bytes(b"OggS...", crate::BlobIdentity::anonymous())
        .expect("clip");
    for message in [ContextMessage::from("text"), rich] {
        let expected = InternalPromptContent::DataWithAudio(
            message,
            Box::new(crate::AudioReference { blob: blob.clone() }),
        );
        let bytes = crate::encode_message_to_vec(&expected).expect("encode transcript with audio");
        let decoded: InternalPromptContent =
            crate::decode_message_from_slice(&bytes).expect("decode transcript with audio");
        assert_eq!(decoded, expected);
    }
}
