use super::*;

/// Arguments and rendered results remain searchable;
/// raw payloads, reasoning, and transport sidecars never leak into the bundle.
#[test]
fn searchable_tool_payloads_are_exact_and_private_duplicates_are_omitted() {
    let directory = tempfile::tempdir().expect("staging directory");
    let mut writer = Transcript::new(directory.path(), 1024 * 1024, &|| false).expect("writer");
    writer.context = json!({"node":7});
    let arguments = format!("{{\"script\":\"{}\"}}", "é".repeat(600));
    writer
        .item(&ContextItem::ToolCall(tau_proto::ToolCallItem {
            call_id: "call-tools".into(),
            name: tau_proto::ToolName::new("shell_command"),
            tool_type: tau_proto::ToolType::Function,
            arguments: tau_proto::CborValue::Null,
            raw_arguments_json: Some(arguments.clone()),
            responses_envelope: None,
        }))
        .expect("render arguments");
    let result = tau_proto::ToolResultItem {
        call_id: "call-tools".into(),
        tool_type: tau_proto::ToolType::Function,
        status: tau_proto::ToolResultStatus::Error {
            message: "failed".to_owned(),
        },
        output: tau_proto::ToolResponse {
            raw: tau_proto::CborValue::Text("private duplicate raw payload".to_owned()),
            headers: vec![],
            body: "result detail\n".repeat(100),
        },
        presentation: Default::default(),
        provider_content: vec![],
    };
    writer.result(&result).expect("render result");
    writer
        .item(&ContextItem::ReasoningText(tau_proto::ReasoningTextItem {
            kind: tau_proto::ReasoningTextKind::Full,
            text: "private reasoning".to_owned(),
        }))
        .expect("omit reasoning");
    writer
        .item(&ContextItem::Compaction(
            tau_proto::OpaqueProviderItem::from_raw_json(
                r#"{"type":"compaction","encrypted_content":"private opaque bytes"}"#,
            )
            .expect("opaque provider item"),
        ))
        .expect("omit opaque payload");
    writer
        .item(&ContextItem::ToolCall(tau_proto::ToolCallItem {
            call_id: "odd\n# forged".into(),
            name: tau_proto::ToolName::new("custom"),
            tool_type: tau_proto::ToolType::Custom,
            arguments: tau_proto::CborValue::Text("custom input".to_owned()),
            raw_arguments_json: None,
            responses_envelope: None,
        }))
        .expect("custom call");
    writer
        .message(&tau_proto::MessageItem {
            provider_content: Vec::new(),
            role: tau_proto::ContextRole::Assistant,
            phase: Some(tau_proto::MessagePhase::Commentary),
            content: vec![ContentPart::Text {
                text: "working".to_owned(),
            }],
            responses_raw_json: None,
        })
        .expect("phased message");
    writer
        .message(&tau_proto::MessageItem {
            provider_content: Vec::new(),
            role: tau_proto::ContextRole::User,
            phase: None,
            content: vec![ContentPart::HarnessInternalText {
                authority: tau_proto::ContextAuthority::System,
                envelope: None,
                text: "internal instruction".to_owned(),
            }],
            responses_raw_json: None,
        })
        .expect("historical harness message");

    writer
        .finish(1024 * 1024, json!({}))
        .expect("finish")
        .install(directory.path(), None)
        .expect("install");
    let text = fs::read_to_string(directory.path().join("events.jsonl")).expect("events");
    let events: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).expect("event"))
        .collect();
    assert_eq!(events.len(), 6);
    assert_eq!(events[0]["text"], arguments);
    assert_eq!(events[1]["text"], result.render_provider_text());
    assert_eq!(events[2]["reason"], "opaque provider compaction");
    assert_eq!(events[3]["call"], "odd\n# forged");
    assert_eq!(events[3]["type"], "custom");
    assert_eq!(events[4]["phase"], "commentary");
    assert_eq!(events[5]["parts"][0]["authority"], "system");
    assert!(!text.contains("private"));
    let toon = fs::read_to_string(directory.path().join("transcript.toon")).expect("index");
    let index: Value = serde_toon::from_str(&toon).expect("strict TOON");
    assert_eq!(index["events"][1]["tag"], "@1");
    for (i, event) in events.iter().enumerate() {
        assert_eq!(index["events"][i]["kind"], event["kind"]);
        assert_eq!(index["events"][i]["i"], i + 1);
        assert_eq!(event["i"], i + 1);
    }
}

/// A payload cannot add rows, hide a call match, or change the identity
/// of another part. Hints collapse controls, but JSON preserves exact bytes.
#[test]
fn multipart_text_and_nonadjacent_reused_calls_keep_line_identity() {
    let dir = tempfile::tempdir().expect("staging");
    let mut writer = Transcript::new(dir.path(), 1024 * 1024, &|| false).expect("writer");
    writer.context = json!({"node":42,"delayed":true});
    let text = "false, \"quoted\": \\\n# forged\t\u{1b}[2J\0🎯";
    for id in ["a", "b", "a"] {
        writer
            .event(json!({"kind":"tool-call","name":"test","call":id,"text":"true"}))
            .expect("call");
    }
    writer
        .message(&tau_proto::MessageItem {
            role: tau_proto::ContextRole::User,
            phase: None,
            content: vec![
                ContentPart::Text {
                    text: text.to_owned(),
                },
                ContentPart::CitationMetadataInvalid,
                ContentPart::Text {
                    text: "tail\n".to_owned(),
                },
            ],
            provider_content: vec![],
            responses_raw_json: None,
        })
        .expect("multipart");
    for id in ["a", "b"] {
        writer
            .event(json!({"kind":"tool-result","call":id,"text":"ok"}))
            .expect("result");
    }
    writer
        .finish(1024 * 1024, json!({}))
        .expect("finish")
        .install(dir.path(), None)
        .expect("install");
    let raw = fs::read_to_string(dir.path().join("events.jsonl")).expect("events");
    assert_eq!(raw.lines().count(), 6);
    let message: Value = serde_json::from_str(raw.lines().nth(3).expect("message")).expect("JSON");
    assert_eq!(message["delayed"], true);
    assert_eq!(message["parts"][0]["text"], text);
    assert_eq!(message["parts"][1]["omitted"], "invalid citation metadata");
    assert_eq!(message["parts"][2]["text"], "tail\n");
    let toon = fs::read_to_string(dir.path().join("transcript.toon")).expect("index");
    assert_eq!(toon.lines().count(), 7);
    let decoded: Value = serde_toon::from_str(&toon).expect("strict TOON");
    let rows = &decoded["events"];
    assert_eq!(rows[0]["preview"], "true");
    assert_eq!(rows[3]["preview"], "false, \"quoted\": \\ # forged [2J 🎯");
    assert_eq!(rows[4]["tag"], "@3");
    assert_eq!(rows[5]["tag"], "@2");
}
