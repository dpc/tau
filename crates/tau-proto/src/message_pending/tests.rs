use super::*;

/// Freeze the directed request/result wire vocabulary, including the
/// distinction between authoritative empty ownership and unavailable state.
#[test]
fn message_pending_wire_fixtures() {
    let request = crate::HarnessInputMessage::MessagePendingRequest(MessagePendingRequest {
        request_id: "query".to_owned(),
        session_id: "session".parse().expect("session"),
        agent_id: "agent".parse().expect("agent"),
    });
    assert_eq!(
        serde_json::to_value(&request).expect("JSON"),
        serde_json::json!({
            "message": "message_pending_request",
            "payload": { "request_id": "query", "session_id": "session", "agent_id": "agent" }
        })
    );
    let bytes = crate::encode_message_to_vec(&request).expect("encode");
    assert_eq!(
        crate::decode_message_from_slice::<crate::HarnessInputMessage>(&bytes).expect("decode"),
        request
    );
    for outcome in [
        MessagePendingOutcome::Snapshot {
            message_ids: vec![],
        },
        MessagePendingOutcome::Snapshot {
            message_ids: vec![MessageFactId::new("one")],
        },
        MessagePendingOutcome::Unknown {
            reason: "unloaded".to_owned(),
        },
        MessagePendingOutcome::Rejected {
            reason: "scope".to_owned(),
        },
    ] {
        let result = crate::HarnessOutputMessage::MessagePendingResult(MessagePendingResult {
            request_id: "query".to_owned(),
            outcome,
        });
        let bytes = crate::encode_message_to_vec(&result).expect("encode");
        assert_eq!(
            crate::decode_message_from_slice::<crate::HarnessOutputMessage>(&bytes)
                .expect("decode"),
            result
        );
        assert_eq!(
            serde_json::to_value(&result).expect("JSON")["message"],
            "message_pending_result"
        );
    }
}
