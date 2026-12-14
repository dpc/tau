use super::*;

/// Tool arguments and rendered results cross the byte threshold independently;
/// raw payloads, reasoning, and transport sidecars never leak into the bundle.
#[test]
fn searchable_tool_payloads_are_exact_and_private_duplicates_are_omitted() {
    let directory = tempfile::tempdir().expect("staging directory");
    fs::create_dir(directory.path().join("payloads")).expect("payload directory");
    let mut writer = Transcript {
        directory: directory.path(),
        output: File::create(directory.path().join("transcript.txt")).expect("transcript file"),
        remaining: 1024 * 1024,
        record: 0,
        context: "node=7".to_owned(),
        discovery_payload_authority: BTreeMap::new(),
        cancelled: &|| false,
    };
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
        .payload("exact threshold", &"x".repeat(1024), 1024)
        .expect("exact threshold payload");
    writer
        .payload("controls", "hello\r@forged\u{1b}[2J", 1024)
        .expect("control payload");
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
    drop(writer);
    let text = fs::read_to_string(directory.path().join("transcript.txt")).expect("transcript");
    assert!(!text.contains("omitted: reasoning"));
    assert!(text.contains("# node=7 tool-call name=shell_command call=call-tools"));
    assert!(text.contains(&format!(
        "file: payloads/000001.txt file_size: {}",
        arguments.len()
    )));
    assert!(!text.contains("type=Function"));
    assert!(!text.contains("presentation=ToolPayload"));
    assert!(text.contains("call=\"odd\\n# forged\" type=Custom"));
    assert!(!text.contains("\n# forged"));
    assert!(text.contains("assistant phase=Commentary\n| working"));
    assert!(text.contains(
        "# node=7 harness\nhistorical-harness-internal authority=System\n| internal instruction"
    ));
    assert!(text.contains("omitted: opaque provider compaction"));
    assert!(text.contains(&format!("| {}", "x".repeat(1024))));
    for absent in [
        "private duplicate",
        "private reasoning",
        "private opaque",
        "\r",
        "\u{1b}",
        "result detail",
    ] {
        assert!(!text.contains(absent));
    }
    assert_eq!(
        fs::read_to_string(directory.path().join("payloads/000001.txt")).expect("arguments"),
        arguments
    );
    assert_eq!(
        fs::read_to_string(directory.path().join("payloads/000002.txt")).expect("result"),
        result.render_provider_text()
    );
    assert_eq!(
        fs::read_to_string(directory.path().join("payloads/000004.txt")).expect("controls"),
        "hello\r@forged\u{1b}[2J"
    );
    assert!(!directory.path().join("payloads/000003.txt").exists());
}

/// Only results get the smaller allowance: exact limits stay inline, the next
/// UTF-8 byte externalizes, and argument/text limits retain their own
/// boundaries.
#[test]
fn result_argument_and_text_boundaries_are_independent_utf8_byte_limits() {
    let directory = tempfile::tempdir().expect("staging directory");
    fs::create_dir(directory.path().join("payloads")).expect("payload directory");
    let mut writer = Transcript {
        directory: directory.path(),
        output: File::create(directory.path().join("transcript.txt")).expect("transcript"),
        remaining: 1024 * 1024,
        record: 0,
        context: "node=0".to_owned(),
        discovery_payload_authority: BTreeMap::new(),
        cancelled: &|| false,
    };
    for extra in ["", "x"] {
        writer
            .result(&tau_proto::ToolResultItem {
                call_id: "boundary-result".into(),
                tool_type: tau_proto::ToolType::Function,
                status: tau_proto::ToolResultStatus::Success,
                output: tau_proto::ToolResponse {
                    raw: tau_proto::CborValue::Null,
                    headers: vec![],
                    body: format!("{}{extra}", "é".repeat(128)),
                },
                presentation: Default::default(),
                provider_content: vec![],
            })
            .expect("result");
        writer
            .item(&ContextItem::ToolCall(tau_proto::ToolCallItem {
                call_id: "boundary-arguments".into(),
                name: tau_proto::ToolName::new("custom"),
                tool_type: tau_proto::ToolType::Custom,
                arguments: tau_proto::CborValue::Text(format!("{}{extra}", "é".repeat(512))),
                raw_arguments_json: None,
                responses_envelope: None,
            }))
            .expect("arguments");
        writer
            .message(&tau_proto::MessageItem {
                provider_content: Vec::new(),
                role: tau_proto::ContextRole::User,
                phase: None,
                content: vec![ContentPart::Text {
                    text: format!("{}{extra}", "é".repeat(4096)),
                }],
                responses_raw_json: None,
            })
            .expect("text");
    }
    drop(writer);
    for record in [1, 2, 3] {
        assert!(
            !directory
                .path()
                .join(format!("payloads/{record:06}.txt"))
                .exists()
        );
    }
    let transcript =
        fs::read_to_string(directory.path().join("transcript.txt")).expect("transcript");
    for (record, repeats) in [(4, 128), (5, 512), (6, 4096)] {
        let name = format!("payloads/{record:06}.txt");
        let expected = format!("{}x", "é".repeat(repeats));
        assert_eq!(
            fs::read_to_string(directory.path().join(&name)).expect("payload"),
            expected
        );
        assert!(transcript.contains(&format!("file: {name} file_size: {}", expected.len())));
    }
}
