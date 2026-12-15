use super::*;

/// Only canonical authority selects the carrier. Preserve projected peer and
/// extension envelopes, their metadata, and each supported text part in order.
#[test]
fn classified_context_lowers_without_dropping_instructions() {
    let mut budget = ImageRequestBudget {
        audio: false,
        supported: false,
        responses_lite: false,
        image_bytes: 0,
        data_url_bytes: 0,
    };
    let mut lowered = Vec::new();
    let peer = tau_proto::SemanticEnvelope::PeerMessage.render_fields_at(
        tau_proto::UnixMicros::new(42),
        &[
            ("sender_session", "other".into()),
            ("sender_agent", "observer".into()),
        ],
        "observed <user>payload</user>",
    );
    let extension = tau_proto::SemanticEnvelope::ExtensionOutput.render("passive output");
    let notice = tau_proto::SemanticEnvelope::SessionNotice.render("scoped instruction");
    for (role, texts) in [
        (ContextRole::User, vec![&peer]),
        (ContextRole::System, vec![&notice]),
        (ContextRole::ToolData, vec![&peer, &extension]),
    ] {
        let item = ContextItem::Message(MessageItem {
            provider_content: Vec::new(),
            role,
            content: texts
                .into_iter()
                .map(|text| ContentPart::Text { text: text.clone() })
                .collect(),
            phase: None,
            responses_raw_json: None,
        });
        convert_context_item(&item, &mut budget, &mut lowered);
    }
    assert_eq!(
        serde_json::to_value(lowered).expect("wire"),
        serde_json::json!([
            {"role":"user", "content":[{"type":"input_text", "text":peer}]},
            {"role":"developer", "content":[{"type":"input_text", "text":notice}]},
            {"type":"function_call_output", "name":"tool_data", "namespace":"agent", "output":[
                {"type":"input_text", "text":peer}, {"type":"input_text", "text":extension}
            ]}
        ])
    );
}
