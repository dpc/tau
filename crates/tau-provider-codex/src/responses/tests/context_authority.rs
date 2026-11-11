use super::*;

/// Codex must retain scoped instructions in place and represent unlinked data
/// without manufacturing a function call or result.
#[test]
fn classified_context_lowers_without_dropping_instructions() {
    let mut budget = ImageRequestBudget {
        supported: false,
        responses_lite: false,
        image_bytes: 0,
        data_url_bytes: 0,
    };
    let mut lowered = Vec::new();
    for role in [
        ContextRole::User,
        ContextRole::System,
        ContextRole::ToolData,
    ] {
        let item = ContextItem::Message(MessageItem {
            role: role.clone(),
            content: vec![ContentPart::Text {
                text: tau_proto::SemanticEnvelope::SessionNotice.render("scoped content"),
            }],
            phase: None,
            responses_raw_json: None,
        });
        let before = item.clone();
        convert_context_item(&item, true, &mut budget, &mut lowered);
        assert_eq!(item, before);
    }
    let json = serde_json::to_value(lowered).expect("wire");
    let messages = json.as_array().expect("messages");
    assert_eq!(messages.len(), 3);
    for (message, role) in messages.iter().zip(["user", "developer", "user"]) {
        assert_eq!(message["role"], role);
        assert!(
            message["content"][0]["text"]
                .as_str()
                .expect("text")
                .contains("<session_notice>")
        );
        assert!(message.get("call_id").is_none());
        assert!(message.get("tool_calls").is_none());
    }
}
