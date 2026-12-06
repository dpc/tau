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
