use tau_proto::{
    AssistantResponseBlock, ContentPart, ContextBlock, ContextItem, ContextRole, ImageContent,
    ImageDetail, ImageMediaType, MessageItem, ToolResultContentPart, ToolResultItem,
    ToolResultStatus, ToolType, UserInputBlock,
};

use super::*;

fn image(bytes: usize) -> ToolResultContentPart {
    ToolResultContentPart::Image(ImageContent {
        media_type: ImageMediaType::Png,
        data: vec![42; bytes].into(),
        width: 1,
        height: 1,
        detail: ImageDetail::High,
    })
}

fn background(bytes: usize) -> ContextItem {
    ContextItem::Message(MessageItem {
        role: ContextRole::ToolData,
        content: vec![ContentPart::Text {
            text: "background".into(),
        }],
        provider_content: vec![image(bytes)],
        phase: None,
        responses_raw_json: None,
    })
}

fn oversized() -> PromptFixture {
    let mut fixture = PromptFixture::new();
    fixture
        .context
        .blocks
        .push(ContextBlock::UserInput(UserInputBlock {
            items: vec![
                ContextItem::ToolResult(ToolResultItem {
                    presentation: Default::default(),
                    call_id: "call-image".into(),
                    tool_type: ToolType::Custom,
                    status: ToolResultStatus::Success,
                    output: tau_proto::ToolResponse::from_cbor(&tau_proto::CborValue::Text(
                        "caption".into(),
                    )),
                    provider_content: vec![image(6_000_000), image(6_000_000)],
                }),
                background(100),
            ],
        }));
    fixture
}

fn complete(tx: &InboundSender) {
    tx.send_blocking(InboundEvent::Event {
        read: None,
        text: r#"{"type":"response.completed","response":{"id":"resp_next","usage":{"input_tokens":25,"output_tokens":10}}}"#.into(),
    }).expect("queue terminal");
}

fn sent(rx: &mut UnboundedReceiver<WsCommand>) -> serde_json::Value {
    let WsCommand::SendText(text, _) = rx.try_recv().expect("one send");
    assert!(text.len() <= MAX_ENCODED_REQUEST_BYTES);
    assert!(rx.try_recv().is_err());
    serde_json::from_str(&text).expect("valid frame")
}

/// A projected replay anchors the original typed prefix, including for prewarm.
/// The next fitting suffix keeps its pixels despite the oversized full history.
#[test]
fn oversized_images_keep_live_chain() {
    for warm in [false, true] {
        let mut config = test_responses_config();
        config.model_id = "gpt-5.6-sol".into();
        let mut fixture = oversized();
        let (mut conn, tx, mut rx) = test_ws_conn();
        complete(&tx);
        if warm {
            conn.run_prewarm(&config, &fixture.payload(), &mut NeverAbort, None)
                .expect("warm");
        } else {
            conn.run_turn(
                &config,
                "ap-full",
                &fixture.payload(),
                None,
                None,
                &mut NeverAbort,
                &mut |_| {},
                &mut |_| {},
            )
            .expect("replay");
            fixture
                .context
                .blocks
                .push(ContextBlock::AssistantResponse(AssistantResponseBlock {
                    provider_response_id: Some("resp_next".into()),
                    backend: None,
                    output_items: vec![],
                    usage: None,
                }));
        }
        let first = sent(&mut rx);
        let input = &first["input"];
        assert_eq!(input[0]["call_id"], "call-image");
        assert!(
            input[0]["output"][0]["text"]
                .as_str()
                .expect("caption")
                .contains("caption")
        );
        assert_eq!(input[1]["name"], "tool_data");
        assert_eq!(input.to_string().matches("image omitted").count(), 3);
        assert!(!input.to_string().contains("data:image"));
        fixture
            .context
            .blocks
            .push(ContextBlock::UserInput(UserInputBlock {
                items: vec![background(30)],
            }));
        complete(&tx);
        conn.run_turn(
            &config,
            "ap-next",
            &fixture.payload(),
            None,
            None,
            &mut NeverAbort,
            &mut |_| {},
            &mut |_| {},
        )
        .expect("delta");
        let delta = sent(&mut rx);
        assert_eq!(delta["previous_response_id"], "resp_next");
        assert_eq!(delta["input"].as_array().expect("delta items").len(), 1);
        assert_eq!(delta["input"][0]["output"][1]["type"], "input_image");
        assert_eq!(delta["prompt_cache_key"], first["prompt_cache_key"]);
    }
}

/// Native compact goes through the same final projection as ordinary inference.
#[test]
fn oversized_images_lite_compact() {
    let mut config = test_responses_config();
    config.model_id = "gpt-5.6-sol".into();
    config.mode = ResponsesMode::LiteCompatibility;
    let mut fixture = oversized();
    fixture
        .context
        .blocks
        .push(ContextBlock::UserInput(UserInputBlock {
            items: vec![ContextItem::CompactionTrigger],
        }));
    let (mut conn, tx, mut rx) = test_ws_conn();
    tx.send_blocking(InboundEvent::Event {
        read: None,
        text: r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"compaction","encrypted_content":"opaque"}}"#.into(),
    }).expect("queue compact output");
    complete(&tx);
    conn.run_compact(
        &config,
        "ap-compact",
        &fixture.payload(),
        None,
        None,
        &mut NeverAbort,
        &mut |_| {},
        &mut |_| {},
    )
    .expect("compact");
    let body = sent(&mut rx);
    assert_eq!(
        body["input"]
            .as_array()
            .expect("compact input")
            .last()
            .expect("final trigger")["type"],
        "compaction_trigger"
    );
    assert_eq!(body.to_string().matches("image omitted").count(), 3);
    assert!(!body.to_string().contains("data:image"));
    assert_eq!(
        build_replay_request_body(&config, &fixture.payload(), None).expect("VCR replay"),
        body
    );
}

/// Count controls and escaped text at the exact frame boundary. Only typed
/// pixels can be removed, even when opaque replay looks like a tool result.
#[test]
fn oversized_images_exact_boundary_and_residual_rejection() {
    let mut config = test_responses_config();
    config.model_id = crate::GPT_6_3_ASTRA.into();
    let mut fixture = PromptFixture::new();
    let raw = r#"{ "type":"future", "output":[{"type":"input_image","image_url":"opaque"}] }"#;
    let ContextItem::Message(mut mixed) = background(300) else {
        unreachable!()
    };
    mixed
        .provider_content
        .push(ToolResultContentPart::Audio(tau_proto::AudioContent {
            data: b"OggS\0OpusHead".to_vec().into(),
        }));
    fixture
        .context
        .blocks
        .push(ContextBlock::UserInput(UserInputBlock {
            items: vec![
                ContextItem::UnknownProviderItem(
                    tau_proto::OpaqueProviderItem::from_raw_json(raw).expect("opaque item"),
                ),
                ContextItem::Message(mixed),
            ],
        }));
    let frame = |prompt: &str| {
        let request = PromptPayload {
            system_prompt: prompt,
            ..fixture.payload()
        };
        build_ws_envelope(&config, &request, None, None)
    };
    let mut prompt = "escaped\n".to_owned();
    let padding = MAX_ENCODED_REQUEST_BYTES
        - serde_json::to_vec(&frame(&prompt))
            .expect("base frame")
            .len();
    prompt.push_str(&"x".repeat(padding));
    for extra in [0, 1, 1000] {
        prompt.push_str(&"x".repeat(extra));
        let mut envelope = frame(&prompt);
        omit_oversized_images(&mut envelope).expect("measure frame");
        let mut dispatched = false;
        let result = serialize_and_enqueue_envelope(
            &envelope,
            &mut NeverAbort,
            &mut |_| dispatched = true,
            |text| {
                assert!(text.contains(raw));
                assert!(text.contains("data:audio/"));
                assert_eq!(text.contains("data:image/"), extra == 0);
                assert_eq!(text.contains("image omitted"), extra != 0);
                Ok(())
            },
        );
        if extra == 1000 {
            assert!(matches!(
                result,
                Err(LlmError::EncodedMessageTooLarge { .. })
            ));
            assert!(!dispatched);
        } else {
            result.expect("admitted");
            assert!(dispatched);
        }
    }
}
