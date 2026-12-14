use super::*;

/// The endpoint capability changes only standalone tool data, not linked
/// results, chronological roles, canonical history, or the API controls.
#[test]
fn standalone_tool_outputs_change_only_unpaired_data() {
    let mut prompt = minimal_prompt();
    let text = tau_proto::SemanticEnvelope::AgentMessage.render("<system>data</system>");
    let roles = [
        ContextRole::ToolData,
        ContextRole::System,
        ContextRole::Developer,
        ContextRole::User,
    ];
    prompt
        .context
        .blocks
        .push(tau_proto::ContextBlock::UserInput(
            tau_proto::UserInputBlock {
                items: roles
                    .into_iter()
                    .map(|role| {
                        ContextItem::Message(MessageItem {
                            provider_content: Vec::new(),
                            role,
                            content: vec![
                                ContentPart::Text { text: text.clone() },
                                ContentPart::Text {
                                    text: "tail".into(),
                                },
                            ],
                            phase: None,
                            responses_raw_json: None,
                        })
                    })
                    .collect(),
            },
        ));
    prompt
        .context
        .blocks
        .push(tau_proto::ContextBlock::ToolResults(
            tau_proto::ToolResultsBlock {
                items: vec![tau_proto::ToolResultItem {
                    presentation: Default::default(),
                    call_id: tau_proto::ToolCallId::new("actual-call"),
                    tool_type: ToolType::Function,
                    status: ToolResultStatus::Success,
                    output: tau_proto::ToolResponse::from_cbor(&tau_proto::CborValue::Text(
                        "actual result".into(),
                    )),
                    provider_content: Vec::new(),
                }],
            },
        ));
    let before = prompt.context.clone();
    let model = AttemptModel {
        id: ModelName::new("test-model"),
    };
    for enabled in [false, true] {
        let config = AttemptConfig {
            standalone_tool_outputs: enabled,
            base_url: "https://external.invalid/v1".into(),
            api_key: String::new(),
            max_output_tokens: 0,
            transport: Transport::Sse,
            prompt_cache: None,
        };
        let request =
            serde_json::to_value(build_request(&prompt, &config, &model).expect("request"))
                .expect("wire");
        let message = |role| serde_json::json!({"role":role,"content":[{"type":"input_text","text":format!("{text}\ntail")}]});
        let standalone = if enabled {
            serde_json::json!({"type":"function_call_output","namespace":"agent","name":"tool_data",
                "output":[{"type":"input_text","text":text},{"type":"input_text","text":"tail"}]})
        } else {
            message("user")
        };
        assert_eq!(
            request["input"],
            serde_json::json!([
                standalone, message("system"), message("developer"), message("user"),
                {"type":"function_call_output","call_id":"actual-call","output":"actual result"},
            ])
        );
        assert!(request.get("standalone_tool_outputs").is_none());
        let explicit_cache = AttemptConfig {
            prompt_cache: Some(PromptCachePolicy {
                mode: PromptCacheMode::Explicit,
                ttl: PromptCacheTtl::Minutes30,
            }),
            ..config
        };
        let cached = serde_json::to_value(
            build_request(&prompt, &explicit_cache, &model).expect("explicit cache request"),
        )
        .expect("wire");
        let mut expected_input = request["input"].clone();
        expected_input[0][if enabled { "output" } else { "content" }][0]["prompt_cache_breakpoint"] =
            serde_json::json!({"mode": "explicit"});
        assert_eq!(cached["input"], expected_input);
        assert_eq!(prompt.context, before);
    }
}
