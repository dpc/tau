//! Summary compactor output validation regression tests.

use std::num::{NonZeroU32, NonZeroU64};

use super::*;

/// Exact public Sol selection must omit tool wire controls even when a profile
/// enables them, while proxies and other models retain their own contracts.
#[test]
fn sol_toolless_compat_is_exact_and_omits_selectors() {
    for (endpoint, model_id, supported) in [
        ("https://api.openai.com/v1", "gpt-6.1-sol", false),
        ("https://api.openai.com/v1/", "gpt-6.1-sol", false),
        ("https://api.openai.com/v1", "gpt-6.1-terra", false),
        ("https://api.openai.com/v1/", "gpt-6.1-terra", false),
        ("https://api.openai.com/v1", "gpt-6.2-astra", false),
        ("https://api.openai.com/v1/", "gpt-6.2-sol", false),
        ("https://proxy.example/v1", "gpt-6.2-astra", true),
        ("https://proxy.example/v1", "gpt-6.2-sol", true),
        ("https://proxy.example/v1", "gpt-6.1-terra", true),
        ("https://proxy.example/v1", "gpt-6.1-sol", true),
        ("https://api.openai.com/v1", "gpt-6-sol", true),
    ] {
        let provider = ChatCompletionsProvider {
            base_url: endpoint.into(),
            ..ChatCompletionsProvider::default()
        };
        let model: ChatCompletionsModel = serde_json::from_value(serde_json::json!({
            "id": model_id,
            "input_modalities": ["image"],
            "tool_result_modalities": ["image"],
            "compat": {"tool_choice": true, "parallel_tool_calls": true}
        }))
        .expect("model");
        let compat = model_compat(&provider, &model);
        assert_eq!(compat.tool_choice, supported);
        assert_eq!(compat.parallel_tool_calls, supported);
        assert_eq!(model.supports_image_tool_results(&provider), supported);
    }
}

/// A model switch must reject historical tool traffic locally, rather than
/// submit unsupported history or silently lose it on the text-only endpoint.
#[test]
fn sol_toolless_route_rejects_history_before_dispatch() {
    for model_id in [
        "gpt-6.1-sol",
        "gpt-6.1-terra",
        "gpt-6.2-astra",
        "gpt-6.2-sol",
    ] {
        let provider = ChatCompletionsProvider {
            base_url: "https://api.openai.com/v1".into(),
            ..ChatCompletionsProvider::default()
        };
        let model: ChatCompletionsModel = serde_json::from_value(serde_json::json!({
            "id": model_id
        }))
        .expect("model");
        let mut prompt = crate::openai_tests::prompt();
        assert!(!has_tool_traffic(&prompt));
        prompt
            .context
            .blocks
            .push(tau_proto::ContextBlock::AssistantResponse(
                tau_proto::AssistantResponseBlock {
                    provider_response_id: None,
                    backend: None,
                    output_items: vec![tau_proto::ContextItem::ToolCall(tau_proto::ToolCallItem {
                        call_id: "old-call".into(),
                        name: tau_proto::ToolName::new("old_tool"),
                        tool_type: tau_proto::ToolType::Function,
                        arguments: tau_proto::CborValue::Null,
                        raw_arguments_json: None,
                        responses_envelope: None,
                    })],
                    usage: None,
                },
            ));
        let mut bytes = Vec::new();
        let mut writer = tau_proto::PeerOutputWriter::new(&mut bytes);
        let outcome = run_prompt_attempt(
            &prompt.agent_prompt_id,
            &prompt,
            &provider,
            &model,
            false,
            &mut writer,
            &mut || false,
            &crate::test_network_policy(),
            tau_proto::ProviderAttempt::ONE,
        );
        let PromptAttemptOutcome::Terminal { finished, progress } = outcome else {
            panic!("unsupported history must terminalize locally");
        };
        assert_eq!(
            progress,
            tau_provider_chat_completions::SemanticProgress::None
        );
        assert_eq!(
            finished.failure_kind,
            Some(tau_proto::ProviderFailureKind::RequestRejected)
        );
        assert!(finished.backend.is_none());
        assert!(finished.usage.is_none());
        assert!(
            finished
                .error
                .expect("actionable error")
                .contains("Responses profile")
        );
        assert!(bytes.is_empty());
    }
}

/// Preserve whitespace and split words across several allowances, allow an
/// empty successful last fragment, and reject accumulated channel overflows.
#[test]
fn summary_continuation_assembles_exact_fragments_only_on_success() {
    let fragment = |text: &str, reasoning: &str| {
        vec![
            tau_proto::ContextItem::ReasoningText(tau_proto::ReasoningTextItem {
                kind: tau_proto::ReasoningTextKind::Full,
                text: reasoning.to_owned(),
            }),
            tau_proto::ContextItem::Message(tau_proto::MessageItem {
                provider_content: Vec::new(),
                role: tau_proto::ContextRole::Assistant,
                content: vec![tau_proto::ContentPart::Text {
                    text: text.to_owned(),
                }],
                phase: None,
                responses_raw_json: None,
            }),
        ]
    };
    let steps = vec![
        tau_proto::LocalSummaryContinuationStep {
            recorded_at: tau_proto::UnixMicros::default(),
            response: tau_proto::AssistantResponseBlock {
                provider_response_id: None,
                backend: None,
                output_items: fragment("sum", "think"),
                usage: None,
            },
            steer: tau_proto::local_summary_continuation_steer(),
        },
        tau_proto::LocalSummaryContinuationStep {
            recorded_at: tau_proto::UnixMicros::default(),
            response: tau_proto::AssistantResponseBlock {
                provider_response_id: None,
                backend: None,
                output_items: fragment("mary\n ", "more"),
                usage: None,
            },
            steer: tau_proto::local_summary_continuation_steer(),
        },
    ];
    let config = SummaryCompactionConfig::default_for(8192).expect("summary support");
    let tail = fragment("done", "");
    assert_eq!(
        validate_local_summary_terminal(
            &tail,
            &steps,
            tau_proto::ProviderStopReason::Length,
            config
        )
        .expect("provisional"),
        tail,
    );
    for (tail, expected) in [(&tail[..], "summary\n done"), (&[][..], "summary\n ")] {
        assert_eq!(
            validate_local_summary_terminal(
                tail,
                &steps,
                tau_proto::ProviderStopReason::EndTurn,
                config
            )
            .expect("assembled summary"),
            vec![tau_proto::ContextItem::LocalCompactionNarrative(
                tau_proto::LocalCompactionNarrativeItem {
                    narrative: expected.to_owned()
                }
            )],
        );
    }
    let narrow = SummaryCompactionConfig::with_overrides(8192, None, NonZeroU64::new(8))
        .expect("valid byte bound")
        .expect("summary support");
    assert!(
        validate_local_summary_terminal(
            &[],
            &steps,
            tau_proto::ProviderStopReason::EndTurn,
            narrow
        )
        .is_err()
    );
    let reasoning_only = fragment("", "thinking");
    assert!(
        validate_local_summary_terminal(
            &reasoning_only,
            &[],
            tau_proto::ProviderStopReason::Length,
            config
        )
        .is_ok()
    );
    assert!(
        validate_local_summary_terminal(
            &reasoning_only,
            &[],
            tau_proto::ProviderStopReason::EndTurn,
            config
        )
        .is_err()
    );
}

/// The serialized cache usage capability reaches the finite backend attempt
/// without URL- or model-based inference.
#[test]
fn cache_usage_capability_lowers_explicitly() {
    let compat: super::super::ChatCompletionsCompat =
        serde_json::from_value(serde_json::json!({"cache_usage": "deep_seek"}))
            .expect("declared DeepSeek compatibility");

    assert_eq!(
        lower_compat(&compat).cache_usage,
        tau_provider_chat_completions::CacheUsageCompat::DeepSeek
    );
    assert_eq!(
        lower_compat(&Default::default()).cache_usage,
        tau_provider_chat_completions::CacheUsageCompat::None
    );
}

/// An explicit route-level selector omission reaches request lowering without
/// being replaced by the ordinary Chat Completions default.
#[test]
fn tool_choice_capability_lowers_explicitly() {
    let compat: super::super::ChatCompletionsCompat =
        serde_json::from_value(serde_json::json!({"tool_choice": false}))
            .expect("selector compatibility");

    assert!(!lower_compat(&compat).tool_choice);
    assert!(lower_compat(&Default::default()).tool_choice);
}

/// Both structurally valid public cache variants must reach the matching
/// adapter mode without a fallback that could discard explicit ownership.
#[test]
fn public_cache_options_lower_by_variant() {
    let lower = |options| {
        let compat: super::super::ChatCompletionsCompat =
            serde_json::from_value(serde_json::json!({
                "openai_prompt_cache": {
                    "key": "agent",
                    "options": options
                }
            }))
            .expect("valid public cache compatibility");
        lower_compat(&compat)
            .prompt_cache
            .expect("lowered cache policy")
    };

    assert_eq!(
        lower(serde_json::json!({"mode": "implicit", "ttl": "30m"})),
        tau_provider_chat_completions::PromptCache {
            mode: tau_provider_chat_completions::PromptCacheMode::Implicit,
            ttl: tau_provider_chat_completions::PromptCacheTtl::Minutes30,
        }
    );
    assert_eq!(
        lower(serde_json::json!({
            "mode": "explicit",
            "ttl": "30m",
            "boundary": "system_prompt"
        })),
        tau_provider_chat_completions::PromptCache {
            mode: tau_provider_chat_completions::PromptCacheMode::Explicit,
            ttl: tau_provider_chat_completions::PromptCacheTtl::Minutes30,
        }
    );
}
use crate::chat_completions::LocalSummaryCompactionConfig;

/// Ensures a bounded free-form narrative becomes one private harness envelope
/// while empty and oversized messages fail.
#[test]
fn narrative_output_is_bounded_and_lowered_to_private_envelope() {
    let config = narrative_config(4096);
    let expected_narrative = "The current task is ready for a later agent.\nA useful fact follows.";
    let item = tau_proto::ContextItem::Message(tau_proto::MessageItem {
        provider_content: Vec::new(),
        role: tau_proto::ContextRole::Assistant,
        content: vec![tau_proto::ContentPart::Text {
            text: expected_narrative.to_owned(),
        }],
        phase: None,
        responses_raw_json: None,
    });

    let accepted = validate_narrative_output(vec![item.clone()], config).expect("valid narrative");
    let tau_proto::ContextItem::LocalCompactionNarrative(envelope) = accepted else {
        panic!("narrative must lower to a private narrative envelope");
    };
    assert_eq!(envelope.narrative, expected_narrative);

    let mut tiny = config;
    tiny.max_output_bytes = NonZeroU64::new(1);
    assert!(validate_narrative_output(vec![item], tiny).is_err());

    let empty = tau_proto::ContextItem::Message(tau_proto::MessageItem {
        provider_content: Vec::new(),
        role: tau_proto::ContextRole::Assistant,
        content: vec![tau_proto::ContentPart::Text {
            text: " \n\t".to_owned(),
        }],
        phase: None,
        responses_raw_json: None,
    });
    assert!(validate_narrative_output(vec![empty], config).is_err());
    let wrong_role = tau_proto::ContextItem::Message(tau_proto::MessageItem {
        provider_content: Vec::new(),
        role: tau_proto::ContextRole::User,
        content: vec![tau_proto::ContentPart::Text {
            text: narrative_text().to_owned(),
        }],
        phase: None,
        responses_raw_json: None,
    });
    assert!(validate_narrative_output(vec![wrong_role], config).is_err());
    assert!(
        validate_narrative_output(vec![tau_proto::ContextItem::CompactionTrigger], config).is_err()
    );
    assert!(
        validate_narrative_output(vec![valid_narrative_item(), valid_narrative_item()], config)
            .is_err()
    );
}

/// Ensures local-summary reasoning is independently bounded and discarded
/// rather than entering the durable synthetic checkpoint.
#[test]
fn narrative_output_discards_separately_bounded_reasoning() {
    let items = vec![
        reasoning_item("private"),
        valid_narrative_item(),
        reasoning_item(" thought"),
    ];

    let accepted = validate_narrative_output(items, narrative_config(128))
        .expect("bounded reasoning and narrative");
    let encoded = serde_json::to_string(&accepted).expect("private narrative envelope");
    assert!(!encoded.contains("private"));
    assert!(!encoded.contains("thought"));

    assert!(
        validate_narrative_output(
            vec![
                reasoning_item(&"x".repeat(64)),
                valid_narrative_item(),
                reasoning_item(&"x".repeat(65)),
            ],
            narrative_config(128),
        )
        .is_err()
    );
}

/// Ensures reasoning never substitutes for the one required assistant message
/// and every non-reasoning side item remains fail-closed.
#[test]
fn narrative_output_requires_one_assistant_message_and_rejects_other_items() {
    let config = narrative_config(4096);
    assert!(validate_narrative_output(vec![reasoning_item("only reasoning")], config).is_err());
    assert!(
        validate_narrative_output(
            vec![
                reasoning_item("before"),
                valid_narrative_item(),
                valid_narrative_item(),
            ],
            config,
        )
        .is_err()
    );
    for unsupported in [
        tau_proto::ContextItem::CompactionTrigger,
        tau_proto::ContextItem::Reasoning(
            tau_proto::OpaqueProviderItem::from_raw_json(r#"{"type":"reasoning"}"#)
                .expect("valid reasoning item"),
        ),
    ] {
        assert!(
            validate_narrative_output(
                vec![
                    reasoning_item("before"),
                    valid_narrative_item(),
                    unsupported
                ],
                config,
            )
            .is_err()
        );
    }
}

/// Assistant final text plus any attempted tool call must fail atomically, so
/// no narrative crosses the extension seam and the harness cannot execute it.
#[test]
fn narrative_output_rejects_text_mixed_with_attempted_tool_call() {
    let attempted_call = tau_proto::ContextItem::ToolCall(tau_proto::ToolCallItem {
        call_id: "call-compaction-must-not-run".into(),
        name: tau_proto::ToolName::new("dangerous"),
        tool_type: tau_proto::ToolType::Function,
        arguments: tau_proto::CborValue::Null,
        raw_arguments_json: Some(r#"{"path":"/must/not/run"}"#.to_owned()),
        responses_envelope: None,
    });
    assert!(
        validate_narrative_output(
            vec![valid_narrative_item(), attempted_call],
            narrative_config(4096),
        )
        .is_err()
    );
}

fn narrative_config(max_output_bytes: u64) -> LocalSummaryCompactionConfig {
    LocalSummaryCompactionConfig {
        max_output_tokens: NonZeroU32::new(512),
        max_output_bytes: NonZeroU64::new(max_output_bytes),
    }
}

fn narrative_text() -> &'static str {
    "Goal:\ngoal\nConstraints:\nnone\nDecisions:\none\nProgress:\ndone\nOpen Work:\nnext\nCritical Facts:\nfact"
}

fn valid_narrative_item() -> tau_proto::ContextItem {
    tau_proto::ContextItem::Message(tau_proto::MessageItem {
        provider_content: Vec::new(),
        role: tau_proto::ContextRole::Assistant,
        content: vec![tau_proto::ContentPart::Text {
            text: narrative_text().to_owned(),
        }],
        phase: None,
        responses_raw_json: None,
    })
}

fn reasoning_item(text: &str) -> tau_proto::ContextItem {
    tau_proto::ContextItem::ReasoningText(tau_proto::ReasoningTextItem {
        kind: tau_proto::ReasoningTextKind::Full,
        text: text.to_owned(),
    })
}
