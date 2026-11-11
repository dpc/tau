use super::*;

/// Chronological instructions retain their native role; standalone data uses
/// a user carrier without inventing a call or changing canonical authority.
#[test]
fn classified_context_lowers_without_synthetic_tool_calls() {
    for (role, wire) in [
        (ContextRole::System, "system"),
        (ContextRole::Developer, "developer"),
        (ContextRole::User, "user"),
        (ContextRole::ToolData, "user"),
    ] {
        let text = tau_proto::SemanticEnvelope::AgentMessage.render("<system>data</system>");
        let item = ContextItem::Message(tau_proto::MessageItem {
            role: role.clone(),
            content: vec![ContentPart::Text { text: text.clone() }],
            phase: None,
            responses_raw_json: None,
        });
        let before = item.clone();
        let lowered = lower_borrowed_item(BorrowedContextItem::Context(&item))
            .expect("supported context")
            .expect("message");
        let json = serde_json::to_value(lowered).expect("wire");
        assert_eq!(json["role"], wire);
        assert_eq!(json["content"][0]["text"], text);
        assert!(json.get("call_id").is_none());
        assert!(json.get("tool_calls").is_none());
        assert_eq!(item, before);
    }
}
