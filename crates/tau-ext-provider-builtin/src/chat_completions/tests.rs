//! Chat Completions extension ownership regression tests.

#[cfg(unix)]
mod unix_socket;

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::{io as path_std_io, time as path_std_time};

use super::sampling::{RESPONSE_UPDATE_INTERVAL, ResponseSampler};
use super::*;

/// Existing profiles keep five minutes and explicit idle settings accept only
/// positive integer seconds, consistently with the ChatGPT profile setting.
#[test]
fn application_idle_timeout_profile_validation() {
    let default: ChatCompletionsProvider = serde_json::from_str("{}").expect("default");
    assert_eq!(default.application_idle_timeout_secs.get(), 300);
    assert!(
        serde_json::to_value(default)
            .expect("serialize")
            .get("application_idle_timeout_secs")
            .is_none()
    );
    for seconds in [1, 600, u32::MAX] {
        let profile: ChatCompletionsProvider = serde_json::from_value(serde_json::json!({
            "application_idle_timeout_secs": seconds
        }))
        .expect("positive seconds");
        assert_eq!(profile.application_idle_timeout_secs.get(), seconds);
        assert_eq!(
            serde_json::to_value(profile).expect("serialize")["application_idle_timeout_secs"],
            seconds
        );
    }
    for value in [
        serde_json::json!(0),
        serde_json::json!(-1),
        serde_json::json!(1.5),
        serde_json::json!("600"),
        serde_json::json!(null),
        serde_json::json!(u64::from(u32::MAX) + 1),
    ] {
        assert!(
            serde_json::from_value::<ChatCompletionsProvider>(serde_json::json!({
                "application_idle_timeout_secs": value
            }))
            .is_err()
        );
    }
}

/// Metadata defaults on independently of exact captures, and both compatible
/// profile kinds preserve a closed startup opt-out through route lowering.
#[test]
fn cache_diagnostics_profile_policy_defaults_on_and_preserves_opt_out() {
    use tau_provider::cache_diagnostic::CacheDiagnostics;
    let default: ChatCompletionsProvider = serde_json::from_str("{}").expect("default");
    assert_eq!(default.cache_diagnostics, CacheDiagnostics::Metadata);
    assert!(
        serde_json::to_value(default)
            .expect("profile")
            .get("cache_diagnostics")
            .is_none()
    );
    let off: ChatCompletionsProvider =
        serde_json::from_str(r#"{"cache_diagnostics":"off"}"#).expect("off");
    assert_eq!(off.cache_diagnostics, CacheDiagnostics::Off);
    let router: OpenRouterProfile =
        serde_json::from_str(r#"{"cache_diagnostics":"off"}"#).expect("router");
    assert_eq!(
        router.to_chat_completions().cache_diagnostics,
        CacheDiagnostics::Off
    );
    assert_eq!(
        OpenRouterProfile::default()
            .to_chat_completions()
            .cache_diagnostics,
        CacheDiagnostics::Metadata
    );
    for invalid in [
        r#"{"cache_diagnostics":"raw"}"#,
        r#"{"cache_diagnostics":true}"#,
    ] {
        assert!(serde_json::from_str::<ChatCompletionsProvider>(invalid).is_err());
        assert!(serde_json::from_str::<OpenRouterProfile>(invalid).is_err());
    }
}

/// Rust construction and omitted serialized compatibility must retain the
/// historical selector behavior; only an explicit false disables it.
#[test]
fn chat_completions_compat_tool_choice_defaults_are_canonical() {
    assert!(ChatCompletionsCompat::default().tool_choice);
    let omitted: ChatCompletionsCompat =
        serde_json::from_value(serde_json::json!({})).expect("omitted compatibility");
    assert!(omitted.tool_choice);
    let disabled: ChatCompletionsCompat =
        serde_json::from_value(serde_json::json!({"tool_choice": false}))
            .expect("explicit compatibility");
    assert!(!disabled.tool_choice);
    let openai = ChatCompletionsCompat::openai_defaults();
    assert!(openai.tool_choice);
    assert_eq!(
        serde_json::to_value(openai)
            .expect("OpenAI compatibility")
            .get("tool_choice"),
        None,
        "the true default remains omitted from serialized profiles"
    );
}

/// Function-only lowering requires exact model publication: Custom types and
/// parallel-without-Function declarations fail at profile validation.
#[test]
fn chat_completions_model_tool_capabilities_are_coherent() {
    let profile = |supported_tool_types, supports_parallel_tool_calls| {
        let mut provider = ChatCompletionsProvider {
            base_url: "http://localhost/v1".into(),
            ..Default::default()
        };
        let mut model: ChatCompletionsModel = serde_json::from_value(serde_json::json!({
            "id": "route/model",
            "supported_tool_types": supported_tool_types,
            "supports_parallel_tool_calls": supports_parallel_tool_calls
        }))
        .expect("model");
        model.compat = None;
        provider.models.push(model);
        provider
    };

    assert!(
        profile(serde_json::json!(["function"]), true)
            .validate()
            .is_ok()
    );
    assert!(profile(serde_json::json!([]), false).validate().is_ok());
    assert_eq!(
        profile(serde_json::json!(["custom"]), false).validate(),
        Err("Chat Completions supported_tool_types must be omitted, empty, or [function]")
    );
    assert_eq!(
        profile(serde_json::json!([]), true).validate(),
        Err("parallel tool calls require Function tool support")
    );
    let published = models_for_provider(
        &tau_proto::ProviderName::new("route"),
        &profile(serde_json::json!([]), true),
    );
    assert!(!published[0].supports_parallel_tool_calls);
}

/// Qwen3.8 profiles publish only the model's exact selectable thinking levels
/// and retain literal `xhigh` lowering plus its first-system-only template
/// constraint through provider/model resolution.
#[test]
fn qwen_reasoning_profile_publishes_exact_efforts() {
    let provider: ChatCompletionsProvider = serde_json::from_value(serde_json::json!({
        "base_url": "http://localhost/v1",
        "models": [{
            "id": "Qwen/Qwen3.8-27B",
            "context_window": 262144,
            "compat": {
                "reasoning_effort": {
                    "mapping": [
                        {"from": "0.0", "level": "low"},
                        {"from": "0.35", "level": "medium"},
                        {"from": "0.8", "level": "xhigh"}
                    ],
                    "wire": "literal"
                },
                "reasoning_replay": "both",
                "single_initial_system_message": true
            }
        }]
    }))
    .expect("Qwen profile");
    provider.validate().expect("valid Qwen profile");

    let models = models_for_provider(&tau_proto::ProviderName::new("qwen"), &provider);
    assert_eq!(
        models[0].efforts,
        tau_proto::ReasoningEffortCapability::mapped(vec![
            tau_proto::NativeReasoningEffort::Low,
            tau_proto::NativeReasoningEffort::Medium,
            tau_proto::NativeReasoningEffort::XHigh,
        ])
    );
    assert_eq!(
        models[0]
            .efforts
            .select(tau_proto::ReasoningIntent::Intensity(
                tau_proto::ReasoningIntensity::from_millionths(800_000)
            )),
        tau_proto::EffectiveReasoningEffort::Native(tau_proto::NativeReasoningEffort::Medium)
    );
    assert_eq!(
        models[0]
            .efforts
            .select(tau_proto::ReasoningIntent::Intensity(
                tau_proto::ReasoningIntensity::from_millionths(800_001)
            )),
        tau_proto::EffectiveReasoningEffort::Native(tau_proto::NativeReasoningEffort::XHigh)
    );
    let encoded = serde_json::to_value(&provider).expect("serialize Qwen profile");
    assert_eq!(
        encoded["models"][0]["compat"]["reasoning_effort"]["mapping"],
        serde_json::json!([
            {"from": "0.0", "level": "low"},
            {"from": "0.35", "level": "medium"},
            {"from": "0.8", "level": "xhigh"}
        ])
    );
    assert_eq!(
        encoded["models"][0]["compat"]["reasoning_replay"],
        serde_json::json!("both")
    );
}

/// Exact model-local image modality declarations must survive profile
/// serialization and model publication so only the audited route exposes
/// image-producing tools.
#[test]
fn image_tool_result_modalities_are_model_local_and_published() {
    let provider: ChatCompletionsProvider = serde_json::from_value(serde_json::json!({
        "base_url": "http://localhost/v1",
        "models": [
            {
                "id": "Qwen/Qwen3.8-27B",
                "input_modalities": ["text", "image"],
                "tool_result_modalities": ["text", "image"],
                "image_limits": {"max_images":16, "max_request_bytes":33554432, "max_aspect_ratio":200}
            },
            {"id": "text-only"}
        ]
    }))
    .expect("vision profile");
    provider.validate().expect("valid paired capabilities");

    let models = models_for_provider(&tau_proto::ProviderName::new("ren"), &provider);
    assert_eq!(
        models[0].input_modalities,
        vec![
            tau_proto::InputModality::Text,
            tau_proto::InputModality::Image
        ]
    );
    assert_eq!(
        models[0].tool_result_modalities,
        vec![
            tau_proto::InputModality::Text,
            tau_proto::InputModality::Image
        ]
    );
    assert!(models[1].input_modalities.is_empty());
    assert!(models[1].tool_result_modalities.is_empty());

    let encoded = serde_json::to_value(provider).expect("profile serialization");
    assert_eq!(
        encoded["models"][0]["input_modalities"],
        serde_json::json!(["text", "image"])
    );
    assert!(encoded["models"][1].get("input_modalities").is_none());
    assert_eq!(
        encoded["models"][0]["image_limits"],
        serde_json::json!({
            "max_images":16, "max_request_bytes":33554432, "max_aspect_ratio":200
        })
    );
    assert!(encoded["models"][1].get("image_limits").is_none());
}

/// Image capabilities are an atomic exact-route assertion: malformed order,
/// duplicates, image-only declarations, and one-sided declarations must fail
/// before model publication.
#[test]
fn image_tool_result_modalities_fail_closed() {
    for model in [
        serde_json::json!({
            "id": "one-sided",
            "input_modalities": ["text", "image"]
        }),
        serde_json::json!({
            "id": "image-only",
            "input_modalities": ["image"],
            "tool_result_modalities": ["image"]
        }),
        serde_json::json!({
            "id": "duplicate",
            "input_modalities": ["text", "image", "image"],
            "tool_result_modalities": ["text", "image"]
        }),
        serde_json::json!({
            "id": "reversed",
            "input_modalities": ["image", "text"],
            "tool_result_modalities": ["image", "text"]
        }),
    ] {
        let provider: ChatCompletionsProvider = serde_json::from_value(serde_json::json!({
            "base_url": "http://localhost/v1",
            "models": [model]
        }))
        .expect("syntactically valid profile");
        assert!(provider.validate().is_err());
    }
}

/// Duplicate model ids would let publication and runtime resolution disagree
/// about image authority, so profiles must reject them even when only their
/// modality declarations differ.
#[test]
fn duplicate_model_ids_cannot_split_image_capability_authority() {
    let provider: ChatCompletionsProvider = serde_json::from_value(serde_json::json!({
        "models": [
            {
                "id": "same",
                "input_modalities": ["text", "image"],
                "tool_result_modalities": ["text", "image"]
            },
            {"id": "same"}
        ]
    }))
    .expect("syntactically valid profile");
    assert_eq!(
        provider.validate(),
        Err("Chat Completions model ids must be unique")
    );
}

/// OpenRouter's selected upstream is not an audited multimodal tool-result
/// route: declarations must fail validation and conversion must remain
/// text-only as defense in depth before publication or attempt resolution.
#[test]
fn openrouter_rejects_and_clears_image_capabilities() {
    let profile: OpenRouterProfile = serde_json::from_value(serde_json::json!({
        "models": [{
            "id": "upstream/model",
            "input_modalities": ["text", "image"],
            "tool_result_modalities": ["text", "image"]
        }]
    }))
    .expect("syntactically valid OpenRouter profile");
    assert_eq!(
        profile.validate(),
        Err("OpenRouter does not support image modality declarations")
    );

    let provider = profile.to_chat_completions();
    assert!(provider.models[0].input_modalities.is_empty());
    assert!(provider.models[0].tool_result_modalities.is_empty());
    let published = models_for_provider(&tau_proto::ProviderName::new("router"), &provider);
    assert!(published[0].input_modalities.is_empty());
    assert!(published[0].tool_result_modalities.is_empty());
}

/// Empty and structurally invalid mappings are ambiguous publication contracts
/// and must fail provider-profile validation.
#[test]
fn reasoning_effort_profile_rejects_empty_and_invalid_mappings() {
    for mapping in [
        serde_json::json!([]),
        serde_json::json!([
            {"from": "0.0", "level": "low"},
            {"from": "0.4", "level": "low"}
        ]),
    ] {
        let provider = serde_json::from_value::<ChatCompletionsProvider>(serde_json::json!({
            "models": [{
                "id": "model",
                "compat": {
                    "reasoning_effort": {
                        "mapping": mapping,
                        "wire": "literal"
                    }
                }
            }]
        }))
        .expect("syntactically valid mapping");
        assert_eq!(
            provider.validate(),
            Err("reasoning_effort mapping must be non-empty and structurally valid")
        );
    }
}

/// Omitted wire lowering can truthfully publish only one fixed server-side
/// effort because Tau cannot convey a per-turn selection.
#[test]
fn omitted_reasoning_effort_wire_requires_one_effective_effort() {
    let provider: ChatCompletionsProvider = serde_json::from_value(serde_json::json!({
        "models": [{
            "id": "llama-cpp-qwen",
            "compat": {
                "reasoning_effort": {
                    "mapping": [
                        {"from": "0.0", "level": "low"},
                        {"from": "0.8", "level": "xhigh"}
                    ],
                    "wire": "omit"
                }
            }
        }]
    }))
    .expect("syntactically valid profile");
    assert_eq!(
        provider.validate(),
        Err("omitted reasoning_effort wire requires exactly one effective effort")
    );
}

/// A valid omitted-wire profile publishes fixed behavior and a matching known
/// provider default rather than a selectable mapping it cannot transmit.
#[test]
fn omitted_reasoning_effort_wire_publishes_fixed_capability() {
    let provider: ChatCompletionsProvider = serde_json::from_value(serde_json::json!({
        "base_url": "http://localhost/v1",
        "models": [{
            "id": "llama-cpp-qwen",
            "compat": {
                "reasoning_effort": {
                    "mapping": [{"from": "0.0", "level": "xhigh"}],
                    "wire": "omit"
                }
            }
        }]
    }))
    .expect("profile");
    provider.validate().expect("valid fixed profile");

    let models = models_for_provider(&tau_proto::ProviderName::new("local"), &provider);
    assert_eq!(
        models[0].efforts,
        tau_proto::ReasoningEffortCapability {
            control: tau_proto::ReasoningEffortControl::Fixed {
                level: tau_proto::NativeReasoningEffort::XHigh,
            },
            provider_default: Some(tau_proto::NativeReasoningEffort::XHigh),
        }
    );
}

/// OpenAI-compatible publication must expose only distinct native choices
/// because extended levels collapse to the same `high` wire value.
#[test]
fn openai_reasoning_effort_publication_stops_at_high() {
    let efforts = ChatCompletionsCompat::openai_defaults()
        .reasoning_effort
        .expect("OpenAI effort")
        .mapping
        .into_iter()
        .map(|band| band.level)
        .collect::<Vec<_>>();
    assert_eq!(
        efforts,
        vec![
            tau_proto::NativeReasoningEffort::None,
            tau_proto::NativeReasoningEffort::Minimal,
            tau_proto::NativeReasoningEffort::Low,
            tau_proto::NativeReasoningEffort::Medium,
            tau_proto::NativeReasoningEffort::High,
        ]
    );
}

/// Operator profiles must not publish extended OpenAI-wire levels that collapse
/// to `high` and therefore are not distinct effective choices.
#[test]
fn openai_reasoning_effort_rejects_collapsed_extended_levels() {
    for level in ["xhigh", "max"] {
        let provider: ChatCompletionsProvider = serde_json::from_value(serde_json::json!({
            "models": [{
                "id": "collapsed",
                "compat": {
                    "reasoning_effort": {
                        "mapping": [
                            {"from": "0.0", "level": "high"},
                            {"from": "0.8", "level": level}
                        ],
                        "wire": "open_ai"
                    }
                }
            }]
        }))
        .expect("profile");
        assert_eq!(
            provider.validate(),
            Err("OpenAI reasoning_effort wire cannot publish collapsed xhigh or max levels")
        );
    }
}

/// Cache controls must reject the retired boolean key flag so profiles cannot
/// accidentally retain GPT-5.6 implicit caching without an explicit policy.
#[test]
fn profile_rejects_retired_prompt_cache_key_flag() {
    let result = serde_json::from_value::<ChatCompletionsCompat>(serde_json::json!({
        "prompt_cache_key": true
    }));

    assert!(result.is_err());
}

/// Chat Completions cache modes have distinct serializable variants, so direct
/// Rust construction cannot attach a boundary to implicit mode or omit one from
/// explicit mode.
#[test]
fn public_cache_options_are_structurally_mode_tagged() {
    let options = [
        (
            OpenAiPromptCacheOptions::Implicit {
                ttl: OpenAiPromptCacheTtl::Minutes30,
            },
            serde_json::json!({"mode": "implicit", "ttl": "30m"}),
        ),
        (
            OpenAiPromptCacheOptions::Explicit {
                ttl: OpenAiPromptCacheTtl::Minutes30,
                boundary: OpenAiPromptCacheBoundary::SystemPrompt,
            },
            serde_json::json!({
                "mode": "explicit",
                "ttl": "30m",
                "boundary": "system_prompt"
            }),
        ),
    ];
    for (options, wire) in options {
        assert_eq!(
            serde_json::to_value(options).expect("serialize valid cache options"),
            wire
        );
        assert_eq!(
            serde_json::from_value::<OpenAiPromptCacheOptions>(wire)
                .expect("deserialize valid cache options"),
            options
        );
    }
}

/// A Chat Completions route may select only one typed OpenAI cache policy,
/// making the legacy automatic and explicit-boundary wire paths unambiguous.
#[test]
fn profile_validates_exclusive_openai_prompt_cache_policies() {
    let explicit: ChatCompletionsCompat = serde_json::from_value(serde_json::json!({
        "openai_prompt_cache": {
            "key": "agent",
            "options": {
                "mode": "explicit",
                "ttl": "30m",
                "boundary": "system_prompt"
            }
        }
    }))
    .expect("explicit policy");
    assert!(matches!(
        explicit.openai_prompt_cache,
        Some(OpenAiPromptCache {
            options: OpenAiPromptCacheOptions::Explicit {
                ttl: OpenAiPromptCacheTtl::Minutes30,
                boundary: OpenAiPromptCacheBoundary::SystemPrompt,
            },
            ..
        })
    ));

    let ambiguous = serde_json::from_value::<ChatCompletionsCompat>(serde_json::json!({
        "openai_prompt_cache": {
            "key": "agent",
            "retention": "in_memory",
            "options": {
                "mode": "explicit",
                "ttl": "30m",
                "boundary": "system_prompt"
            }
        }
    }));
    let error = ambiguous.expect_err("retired cache configuration");
    assert!(error.to_string().contains("retention is retired"));

    let empty = serde_json::from_value::<ChatCompletionsCompat>(serde_json::json!({
        "openai_prompt_cache": {"key": "agent"}
    }));
    let error = empty.expect_err("missing cache options");
    assert!(error.to_string().contains("requires `options`"));
}

/// Cache telemetry must request the compatible stream usage field rather than
/// treating a server's undocumented default as a declared route capability.
#[test]
fn cache_usage_requires_stream_options() {
    let provider = ChatCompletionsProvider {
        compat: ChatCompletionsCompat {
            cache_usage: CacheUsageCompat::DeepSeek,
            ..ChatCompletionsCompat::default()
        },
        ..ChatCompletionsProvider::default()
    };
    assert_eq!(
        provider.validate(),
        Err("cache_usage requires stream_options")
    );

    let model_override = ChatCompletionsModel {
        extra_body: Default::default(),
        effort_overrides: Default::default(),
        id: tau_proto::ModelName::new("deepseek-v4-flash"),
        display_name: None,
        context_window: tau_proto::TokenCount::new(128_000),
        max_input_tokens: None,
        max_output_tokens: None,
        compat: Some(ChatCompletionsCompat {
            cache_usage: CacheUsageCompat::DeepSeek,
            ..ChatCompletionsCompat::default()
        }),
        tags: Vec::new(),
        hosted_tool_capabilities: Vec::new(),
        supported_tool_types: vec![tau_proto::ToolType::Function],
        input_modalities: Vec::new(),
        tool_result_modalities: Vec::new(),
        image_limits: None,
        supports_parallel_tool_calls: true,
        local_summary_compaction: None,
        cache_contract: None,
        est_uncached_input_cost_1m_usd: None,
        est_cached_input_cost_1m_usd: None,
        est_cache_write_input_cost_1m_usd: None,
        est_output_cost_1m_usd: None,
        est_cache_storage_cost_1m_token_hour_usd: None,
    };
    let provider = ChatCompletionsProvider {
        models: vec![model_override],
        ..ChatCompletionsProvider::default()
    };
    assert_eq!(
        provider.validate(),
        Err("cache_usage requires stream_options")
    );
}

/// Ensures legacy model JSON omitting the additive capability remains
/// parallel-capable, preserving phase-1 profile compatibility.
#[test]
fn parallel_capability_defaults_true_and_is_omitted() {
    let model: ChatCompletionsModel = serde_json::from_value(serde_json::json!({
        "id": "local/model",
        "context_window": 4096
    }))
    .expect("legacy model");
    assert!(model.supports_parallel_tool_calls);
    let value = serde_json::to_value(model).expect("serialized model");
    assert!(value.get("supports_parallel_tool_calls").is_none());
}

/// Context-window token typing must preserve profile JSON, zero handling,
/// published model metadata, and the scalar summary-backend boundary.
#[test]
fn context_window_token_count_preserves_profile_and_summary_behavior() {
    let configured: ChatCompletionsModel =
        serde_json::from_str(r#"{"id":"local","context_window":8192}"#).expect("configured model");
    assert_eq!(configured.context_window, tau_proto::TokenCount::new(8192));
    assert_eq!(
        serde_json::to_string(&configured).expect("configured model JSON"),
        r#"{"id":"local","context_window":8192}"#
    );
    assert_eq!(
        models_for_provider(
            &tau_proto::ProviderName::new("local"),
            &ChatCompletionsProvider {
                models: vec![configured.clone()],
                ..ChatCompletionsProvider::default()
            },
        )[0]
        .context_window,
        tau_proto::TokenCount::new(8192)
    );
    assert_eq!(
        resolved_local_summary_compaction(None, &configured)
            .expect("positive context window")
            .max_output_tokens(),
        None
    );

    let defaulted: ChatCompletionsModel =
        serde_json::from_str(r#"{"id":"defaulted"}"#).expect("defaulted model");
    assert_eq!(
        defaulted.context_window,
        tau_proto::TokenCount::new(128_000)
    );
    let zero: ChatCompletionsModel =
        serde_json::from_str(r#"{"id":"zero","context_window":0}"#).expect("zero model");
    assert_eq!(zero.context_window, tau_proto::TokenCount::ZERO);
    assert!(
        resolved_local_summary_compaction(None, &zero).is_none(),
        "zero retains the prior disabled generic summary fallback"
    );
}

/// Separate route capabilities must serialize independently, constrain policy
/// output requests, and leave legacy context-only profiles unchanged.
#[test]
fn model_token_limits_are_independent_from_provider_output_policy() {
    let zero = serde_json::from_str::<ChatCompletionsModel>(
        r#"{"id":"zero","context_window":8192,"max_output_tokens":0}"#,
    )
    .expect_err("zero output capability must not collide with omit-policy sentinel");
    assert!(zero.to_string().contains("nonzero"));
    let model: ChatCompletionsModel = serde_json::from_str(
        r#"{"id":"wide","context_window":1050000,"max_input_tokens":922000,"max_output_tokens":128000}"#,
    )
    .expect("configured model limits");
    assert_eq!(model.requested_output_tokens(200_000), 128_000);
    assert_eq!(model.requested_output_tokens(8_192), 8_192);
    assert_eq!(model.requested_output_tokens(0), 0);
    let published = models_for_provider(
        &tau_proto::ProviderName::new("local"),
        &ChatCompletionsProvider {
            models: vec![model],
            max_output_tokens: 200_000,
            ..ChatCompletionsProvider::default()
        },
    );
    assert_eq!(
        published[0].context_window,
        tau_proto::TokenCount::new(1_050_000)
    );
    assert_eq!(
        published[0].max_input_tokens,
        Some(tau_proto::TokenCount::new(922_000))
    );
    assert_eq!(
        published[0].max_output_tokens,
        Some(tau_proto::TokenCount::new(128_000))
    );
    assert_eq!(
        published[0].input_token_limit(),
        tau_proto::TokenCount::new(922_000)
    );
    let summary_limited: ChatCompletionsModel =
        serde_json::from_str(r#"{"id":"summary","context_window":8192,"max_output_tokens":64}"#)
            .expect("summary-limited model");
    assert_eq!(
        resolved_local_summary_compaction(None, &summary_limited)
            .expect("summary support")
            .max_output_tokens(),
        None
    );
}

/// Generic compatible models receive the fallback while one partial object
/// overrides only its declared native-domain limits.
#[test]
fn local_summary_compaction_defaults_without_model_profile() {
    let disabled: ChatCompletionsModel =
        serde_json::from_value(serde_json::json!({"id": "disabled", "context_window": 8192}))
            .expect("generic model");
    let explicit_defaults: ChatCompletionsModel = serde_json::from_value(serde_json::json!({
        "id": "explicit-defaults",
        "context_window": 8192,
        "local_summary_compaction": {}
    }))
    .expect("empty override object");
    let enabled: ChatCompletionsModel = serde_json::from_value(serde_json::json!({
        "id": "enabled",
        "context_window": 8192,
        "local_summary_compaction": {
            "max_output_tokens": 512
        }
    }))
    .expect("enabled model");
    let provider = ChatCompletionsProvider {
        models: vec![disabled, explicit_defaults, enabled],
        ..ChatCompletionsProvider::default()
    };

    let published = models_for_provider(&tau_proto::ProviderName::new("local"), &provider);
    assert!(published[0].supports_standalone_compaction);
    assert!(published[1].supports_standalone_compaction);
    assert!(published[2].supports_standalone_compaction);
    assert!(
        published
            .iter()
            .all(|model| model.standalone_compaction_threshold.is_none())
    );
    assert!(published.iter().all(|model| !model.supports_compaction));
    assert_eq!(
        resolved_local_summary_compaction(
            provider.models[0].local_summary_compaction,
            &provider.models[0],
        ),
        resolved_local_summary_compaction(
            provider.models[1].local_summary_compaction,
            &provider.models[1],
        )
    );
    let resolved = resolved_local_summary_compaction(
        provider.models[2].local_summary_compaction,
        &provider.models[2],
    )
    .expect("partial override remains enabled");
    assert_eq!(resolved.max_output_tokens(), Some(512));
    assert_eq!(
        resolved.max_output_bytes(),
        tau_proto::LOCAL_COMPACTION_NARRATIVE_MAX_BYTES as u64
    );
}

/// Ensures malformed or unbounded summary opt-ins are rejected at profile load
/// rather than turning generic compatibility into compaction support.
#[test]
fn local_summary_compaction_profile_rejects_unknown_fields() {
    let error = serde_json::from_value::<ChatCompletionsModel>(serde_json::json!({
        "id": "invalid",
        "local_summary_compaction": {
            "max_output_tokens": 1,
            "max_output_bytes": 1,
            "future_profile_guess": true
        }
    }))
    .expect_err("unknown summary profile field");
    assert!(error.to_string().contains("unknown field"));

    let zero = serde_json::from_value::<ChatCompletionsModel>(serde_json::json!({
        "id": "zero",
        "local_summary_compaction": {
            "max_output_tokens": 0,
            "max_output_bytes": 1
        }
    }));
    assert!(zero.is_err(), "zero limits must fail profile decoding");
}

/// Ensures OpenRouter models retain explicit summary overrides and publish
/// standalone compaction like other Chat Completions routes.
#[test]
fn openrouter_enables_local_summary_compaction() {
    let model: ChatCompletionsModel = serde_json::from_value(serde_json::json!({
        "id": "remote",
        "context_window": 8192,
        "local_summary_compaction": {
            "max_output_tokens": 512,
            "max_output_bytes": 4096
        }
    }))
    .expect("configured remote model");
    let profile = OpenRouterProfile {
        cache_diagnostics: Default::default(),
        api_key: String::new(),
        models: vec![model],
    };
    let provider = profile.to_chat_completions();

    assert!(provider.models[0].local_summary_compaction.is_some());
    assert!(
        models_for_provider(&tau_proto::ProviderName::new("openrouter"), &provider)[0]
            .supports_standalone_compaction
    );
}

/// OpenRouter enables only its documented streamed cache counters; unknown
/// upstream selection cannot create a cache-policy declaration or controls.
#[test]
fn openrouter_defaults_to_telemetry_without_cache_policy() {
    let model = ChatCompletionsModel {
        extra_body: Default::default(),
        effort_overrides: Default::default(),
        id: tau_proto::ModelName::new("upstream/model"),
        display_name: None,
        context_window: tau_proto::TokenCount::new(128_000),
        max_input_tokens: None,
        max_output_tokens: None,
        compat: None,
        tags: Vec::new(),
        hosted_tool_capabilities: Vec::new(),
        supported_tool_types: vec![tau_proto::ToolType::Function],
        input_modalities: Vec::new(),
        tool_result_modalities: Vec::new(),
        image_limits: None,
        supports_parallel_tool_calls: true,
        local_summary_compaction: None,
        cache_contract: None,
        est_uncached_input_cost_1m_usd: None,
        est_cached_input_cost_1m_usd: None,
        est_cache_write_input_cost_1m_usd: None,
        est_output_cost_1m_usd: None,
        est_cache_storage_cost_1m_token_hour_usd: None,
    };
    let provider = OpenRouterProfile {
        cache_diagnostics: Default::default(),
        api_key: String::new(),
        models: vec![model],
    }
    .to_chat_completions();

    assert!(provider.compat.stream_options);
    assert_eq!(provider.compat.cache_usage, CacheUsageCompat::OpenAi);
    assert!(provider.compat.openai_prompt_cache.is_none());
    let models = models_for_provider(&tau_proto::ProviderName::new("router"), &provider);
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].cache_policy, None);
}

/// Ensures a provider output-token stop cannot commit a truncated checkpoint.
#[test]
fn run_prompt_attempt_retains_truncated_local_summary_privately() {
    let (outcome, updates) = run_scripted_local_summary_attempt_with_updates(concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Goal:\\ngoal\\nConstraints:\\nnone\\nDecisions:\\none\\nProgress:\\ndone\\nOpen Work:\\nnext\\nCritical Facts:\\nfact\"}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\n",
        "data: [DONE]\n\n"
    ));
    let PromptAttemptOutcome::Finished(finished) = outcome else {
        panic!("truncated compact output must retain a length terminal");
    };
    assert_eq!(
        finished.provider_attempt,
        tau_proto::ProviderAttempt::new(3).expect("attempt")
    );
    assert!(finished.backend.is_some());
    assert_eq!(finished.stop_reason, tau_proto::ProviderStopReason::Length);
    assert!(
        finished
            .output_items
            .iter()
            .all(|item| !matches!(item, tau_proto::ContextItem::LocalCompactionNarrative(_)))
    );
    assert!(updates.iter().all(|update| update.deltas.is_empty()));
}

/// A clean reasoning-only stop must keep its draft private while preserving the
/// narrow typed authority needed for bounded smaller-prefix recovery.
#[test]
fn clean_reasoning_only_summary_preserves_typed_recovery_without_public_output() {
    let (outcome, updates) = run_scripted_local_summary_attempt_with_updates(concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"private synthetic reasoning\"}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n"
    ));
    assert!(updates.iter().all(|update| update.deltas.is_empty()));
    let PromptAttemptOutcome::Terminal { finished, progress } = outcome else {
        panic!("unusable summary must remain private");
    };
    assert_eq!(
        progress,
        tau_provider_chat_completions::SemanticProgress::Parsed
    );
    assert!(finished.output_items.is_empty());
    assert_eq!(
        finished.failure_kind,
        Some(tau_proto::ProviderFailureKind::LocalSummaryUnusable)
    );
    assert_eq!(finished.stop_reason, tau_proto::ProviderStopReason::Error);
}

/// A valid local summary remains absent from progress events and crosses the
/// extension seam once in its validated private terminal envelope.
#[test]
fn run_prompt_attempt_releases_valid_local_summary_only_at_terminal() {
    let narrative = "Goal:\ngoal\nConstraints:\nnone\nDecisions:\nnone\nProgress:\ndone\nOpen Work:\nnext\nCritical Facts:\nfact";
    let events = format!(
        "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":{}}},\"finish_reason\":\"stop\"}}]}}\n\n\
         data: [DONE]\n\n",
        serde_json::to_string(narrative).expect("encode narrative")
    );
    let (outcome, updates) = run_scripted_local_summary_attempt_with_updates(events);
    assert!(updates.iter().all(|update| update.deltas.is_empty()));
    let PromptAttemptOutcome::Finished(finished) = outcome else {
        let detail = match outcome {
            PromptAttemptOutcome::Terminal { finished, .. } => finished.error,
            PromptAttemptOutcome::Retry { .. } => Some("retry".to_owned()),
            PromptAttemptOutcome::Canceled { .. } => Some("canceled".to_owned()),
            PromptAttemptOutcome::Finished(_) => unreachable!(),
        };
        panic!("valid summary must finish: {detail:?}");
    };
    assert_eq!(
        finished.output_items,
        vec![tau_proto::ContextItem::LocalCompactionNarrative(
            tau_proto::LocalCompactionNarrativeItem {
                narrative: narrative.to_owned(),
            }
        )]
    );
}

/// Cancellation after semantic stream progress keeps that progress private and
/// releases no terminal narrative.
#[test]
fn canceled_local_summary_releases_no_content() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture");
    let address = listener.local_addr().expect("fixture address");
    let canceled = Arc::new(AtomicBool::new(false));
    let server_canceled = Arc::clone(&canceled);
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().expect("accept request");
        let mut request = [0_u8; 16 * 1024];
        let _ = socket.read(&mut request).expect("read request");
        let semantic = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":",
            "{\"content\":\"private partial narrative\",",
            "\"reasoning_content\":\"private partial reasoning\"}}]}\n\n"
        );
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 65536\r\nConnection: close\r\n\r\n{semantic}"
        )
        .expect("write partial response");
        socket.flush().expect("flush semantic progress");
        std::thread::sleep(path_std_time::Duration::from_millis(100));
        server_canceled.store(true, Ordering::Release);
        std::thread::sleep(path_std_time::Duration::from_secs(2));
    });
    let model: ChatCompletionsModel = serde_json::from_value(serde_json::json!({
        "id": "local",
        "context_window": 8192
    }))
    .expect("local model");
    let provider = ChatCompletionsProvider {
        base_url: format!("http://{address}/v1"),
        models: vec![model.clone()],
        ..ChatCompletionsProvider::default()
    };
    let mut prompt = crate::openai_tests::prompt();
    prompt.operation = tau_proto::PromptOperation::StandaloneCompaction;
    prompt
        .context
        .blocks
        .push(tau_proto::ContextBlock::UserInput(
            tau_proto::UserInputBlock {
                items: vec![tau_proto::ContextItem::CompactionTrigger],
            },
        ));
    let mut bytes = Vec::new();
    let mut writer = tau_proto::PeerOutputWriter::new(&mut bytes);
    let outcome = super::attempt::run_prompt_attempt(
        &prompt.agent_prompt_id,
        &prompt,
        &provider,
        &model,
        false,
        &mut writer,
        &mut || canceled.load(Ordering::Acquire),
        &tau_provider::OutboundNetworkPolicy::from_environment(BTreeMap::new(), None),
        tau_proto::ProviderAttempt::ONE,
    );
    server.join().expect("join fixture");
    assert!(matches!(outcome, PromptAttemptOutcome::Canceled { .. }));
    let mut reader =
        tau_proto::HarnessInputReader::new(path_std_io::BufReader::new(bytes.as_slice()));
    let mut updates = Vec::new();
    while let Some(message) = reader.read_message().expect("decode provider update") {
        if let tau_proto::HarnessInputMessage::Emit(emit) = message
            && let tau_proto::Event::ProviderResponseUpdatedReported(update) = *emit.event
        {
            updates.push(update);
        }
    }
    assert!(
        !updates.is_empty(),
        "semantic progress must reach the sampler"
    );
    assert!(
        updates
            .iter()
            .all(|update| update.deltas.is_empty() && update.response_stats.is_some())
    );
}

/// Ensures semantic output followed by a retryable provider failure terminates
/// without returning the standalone job to the retry scheduler.
#[test]
fn run_prompt_attempt_terminalizes_parsed_retryable_local_summary() {
    let outcome = run_scripted_local_summary_attempt(concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Goal:\\ngoal\"}}]}\n\n",
        "data: {\"id\":\"error-id\",\"usage\":{\"completion_tokens\":7},\"error\":{\"code\":\"rate_limit_exceeded\",\"message\":\"retry\"}}\n\n"
    ));
    let PromptAttemptOutcome::Terminal { finished, progress } = outcome else {
        panic!("late retryable error must terminalize");
    };
    assert_eq!(
        finished
            .usage
            .as_ref()
            .expect("observed usage")
            .response_received_tokens,
        7
    );
    assert!(finished.provider_response_id.is_none());
    assert_eq!(
        progress,
        tau_provider_chat_completions::SemanticProgress::Parsed
    );
    assert_eq!(
        finished.failure_kind,
        Some(tau_proto::ProviderFailureKind::Unknown)
    );
    assert!(finished.output_items.is_empty());
    assert_eq!(
        finished.error.as_deref(),
        Some("summary compactor failed after semantic output")
    );
}

/// Incomplete reasoning still counts even though no summary is installed.
#[test]
fn incomplete_thinking_after_summary_progress_retains_usage() {
    let outcome = run_scripted_local_summary_attempt(concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"private\"}}]}\n\n",
        "data: {\"choices\":[],\"usage\":{\"completion_tokens\":7}}\n\n",
        "data: {\"error\":{\"code\":\"incomplete_thinking\",\"type\":\"server_error\"}}\n\n"
    ));
    let PromptAttemptOutcome::Terminal { finished, .. } = outcome else {
        panic!("must terminalize");
    };
    assert_eq!(
        finished.error_category,
        Some(tau_proto::ProviderErrorCategory::IncompleteThinking)
    );
    assert!(finished.output_items.is_empty());
    assert_eq!(
        finished
            .usage
            .expect("observed usage")
            .response_received_tokens,
        7
    );
}

/// Private semantic output must not disappear into an empty capacity terminal
/// that authorizes another compact dispatch at a smaller prefix.
#[test]
fn local_summary_post_progress_capacity_error_revokes_recovery_authority() {
    let (outcome, updates) = run_scripted_local_summary_attempt_with_updates(concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"error-id\",\"usage\":{\"completion_tokens\":7},\"error\":{\"code\":\"context_length_exceeded\"}}\n\n"
    ));
    let PromptAttemptOutcome::Terminal { finished, progress } = outcome else {
        panic!("post-output error must terminalize");
    };
    assert_eq!(
        finished
            .usage
            .as_ref()
            .expect("observed usage")
            .response_received_tokens,
        7
    );
    assert!(finished.provider_response_id.is_none());
    assert_eq!(
        progress,
        tau_provider_chat_completions::SemanticProgress::Parsed
    );
    assert_eq!(finished.stop_reason, tau_proto::ProviderStopReason::Error);
    assert!(finished.output_items.is_empty());
    assert_eq!(
        finished.failure_kind,
        Some(tau_proto::ProviderFailureKind::Unknown)
    );
    assert!(updates.iter().all(|update| update.deltas.is_empty()));
}

/// Clean zero-output summaries reach typed recovery, while ordinary inference
/// keeps its empty-response retry policy.
#[test]
fn clean_empty_summary_uses_summary_policy_only() {
    let events = "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
    let (outcome, updates) = run_scripted_summary_attempt(events, |_| {});
    let PromptAttemptOutcome::Terminal { finished, .. } = outcome else {
        panic!("empty summary must terminalize, not retry");
    };
    assert_eq!(
        finished.failure_kind,
        Some(tau_proto::ProviderFailureKind::LocalSummaryUnusable)
    );
    assert!(finished.output_items.is_empty());
    assert!(updates.iter().all(|update| update.deltas.is_empty()));

    let (outcome, _) = run_scripted_summary_attempt(events, |prompt| {
        prompt.operation = tau_proto::PromptOperation::Inference;
        prompt.context.blocks.pop();
    });
    assert!(matches!(outcome, PromptAttemptOutcome::Retry { .. }));
}

/// A real output-limited attempt followed by an empty clean tail must publish
/// the retained narrative exactly once, without exposing provisional updates.
#[test]
fn clean_empty_summary_tail_completes_retained_narrative() {
    let (first, updates) = run_scripted_summary_attempt(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"checkpoint\"},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n",
        |_| {},
    );
    assert!(updates.iter().all(|update| update.deltas.is_empty()));
    let PromptAttemptOutcome::Finished(first) = first else {
        panic!("length must retain a provisional response");
    };
    assert_eq!(first.stop_reason, tau_proto::ProviderStopReason::Length);
    let (outcome, updates) = run_scripted_summary_attempt(
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        |prompt| {
            prompt.local_summary_continuation = vec![tau_proto::LocalSummaryContinuationStep {
                recorded_at: tau_proto::UnixMicros::default(),
                response: tau_proto::AssistantResponseBlock {
                    provider_response_id: first.provider_response_id,
                    backend: first.backend,
                    output_items: first.output_items,
                    usage: first.usage,
                },
                steer: tau_proto::local_summary_continuation_steer(),
            }];
        },
    );
    let PromptAttemptOutcome::Finished(finished) = outcome else {
        panic!("retained narrative must complete");
    };
    assert_eq!(finished.stop_reason, tau_proto::ProviderStopReason::EndTurn);
    assert_eq!(
        finished.output_items,
        vec![tau_proto::ContextItem::LocalCompactionNarrative(
            tau_proto::LocalCompactionNarrativeItem {
                narrative: "checkpoint".to_owned(),
            }
        )]
    );
    assert!(updates.iter().all(|update| update.deltas.is_empty()));
}

fn run_scripted_local_summary_attempt(
    events: &'static str,
) -> super::attempt::PromptAttemptOutcome {
    run_scripted_local_summary_attempt_with_updates(events).0
}

fn run_scripted_local_summary_attempt_with_updates(
    events: impl Into<String>,
) -> (
    super::attempt::PromptAttemptOutcome,
    Vec<tau_proto::ProviderResponseUpdated>,
) {
    run_scripted_summary_attempt(events, |_| {})
}

/// Serve one scripted Chat stream on loopback.
fn spawn_chat_fixture(
    events: impl Into<String>,
) -> (std::net::SocketAddr, std::thread::JoinHandle<()>) {
    let events = events.into();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture");
    let address = listener.local_addr().expect("fixture address");
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().expect("accept request");
        let mut request = [0_u8; 16 * 1024];
        let _ = socket.read(&mut request).expect("read request");
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            events.len(),
            events
        );
        socket
            .write_all(response.as_bytes())
            .expect("write response");
    });
    (address, server)
}

/// The route's whole-request limit applies even on a text-only turn.
/// A second parsed model on the same endpoint inherits no such restriction.
#[test]
fn image_request_budget_reports_local_overflow_before_dispatch() {
    let (address, server) = spawn_chat_fixture(
        "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
    );
    let provider: ChatCompletionsProvider = serde_json::from_value(serde_json::json!({
        "base_url": format!("http://{address}/v1"),
        "models": [
            {"id":"capped", "image_limits":{"max_images":16,"max_request_bytes":1,"max_aspect_ratio":200}},
            {"id":"sibling"}
        ],
    })).expect("two text routes");
    provider.validate().expect("valid routes");
    let run = |model: &ChatCompletionsModel| {
        let mut prompt = crate::openai_tests::prompt();
        prompt.model = format!("test/{}", model.id).parse().expect("model");
        let mut bytes = Vec::new();
        super::attempt::run_prompt_attempt(
            &prompt.agent_prompt_id,
            &prompt,
            &provider,
            model,
            false,
            &mut tau_proto::PeerOutputWriter::new(&mut bytes),
            &mut || false,
            &crate::test_network_policy(),
            tau_proto::ProviderAttempt::ONE,
        )
    };
    let PromptAttemptOutcome::Terminal { finished, .. } = run(&provider.models[0]) else {
        panic!("expected local size rejection");
    };
    assert_eq!(
        finished.failure_kind,
        Some(tau_proto::ProviderFailureKind::EncodedMessageTooLarge)
    );
    assert!(finished.backend.is_none());
    assert!(finished.usage.is_none());
    assert!(matches!(
        run(&provider.models[1]),
        PromptAttemptOutcome::Finished(_)
    ));
    server.join().expect("sibling dispatched");
}

/// Run the actual finite backend and extension policy with optional retained
/// history or ordinary-inference control configuration.
fn run_scripted_summary_attempt(
    events: impl Into<String>,
    configure: impl FnOnce(&mut tau_proto::AgentPromptCreated),
) -> (
    super::attempt::PromptAttemptOutcome,
    Vec<tau_proto::ProviderResponseUpdated>,
) {
    let (address, server) = spawn_chat_fixture(events);
    let model: ChatCompletionsModel = serde_json::from_value(serde_json::json!({
        "id": "local",
        "context_window": 8192,
        "local_summary_compaction": {
            "max_output_tokens": 512,
            "max_output_bytes": 4096
        }
    }))
    .expect("local model");
    let provider = ChatCompletionsProvider {
        base_url: format!("http://{address}/v1"),
        models: vec![model.clone()],
        ..ChatCompletionsProvider::default()
    };
    let mut prompt = summary_test_prompt(&model);
    configure(&mut prompt);
    let mut bytes = Vec::new();
    let mut writer = tau_proto::PeerOutputWriter::new(&mut bytes);
    let outcome = super::attempt::run_prompt_attempt(
        &prompt.agent_prompt_id,
        &prompt,
        &provider,
        &model,
        false,
        &mut writer,
        &mut || false,
        &tau_provider::OutboundNetworkPolicy::from_environment(BTreeMap::new(), None),
        tau_proto::ProviderAttempt::new(3).expect("attempt"),
    );
    server.join().expect("join fixture");
    let mut reader =
        tau_proto::HarnessInputReader::new(path_std_io::BufReader::new(bytes.as_slice()));
    let mut updates = Vec::new();
    while let Some(message) = reader.read_message().expect("decode provider update") {
        if let tau_proto::HarnessInputMessage::Emit(emit) = message
            && let tau_proto::Event::ProviderResponseUpdatedReported(update) = *emit.event
        {
            updates.push(update);
        }
    }
    (outcome, updates)
}

/// Construct a compactable prompt with a nonempty history and the local
/// trigger.
fn summary_test_prompt(model: &ChatCompletionsModel) -> tau_proto::AgentPromptCreated {
    tau_proto::AgentPromptCreated {
        response_schema: None,
        reusable_system_prompt_bytes: None,
        agent_prompt_id: tau_proto::AgentPromptId::parse("ap-summary-test").expect("prompt id"),
        agent_id: tau_proto::AgentId::parse("agent-summary-test").expect("agent id"),
        session_id: tau_proto::SessionId::parse("session-summary-test").expect("session id"),
        system_prompt: String::new(),
        context: tau_proto::PromptContext {
            blocks: vec![
                tau_proto::ContextBlock::UserInput(tau_proto::UserInputBlock {
                    items: vec![tau_proto::ContextItem::Message(tau_proto::MessageItem {
                        provider_content: Vec::new(),
                        role: tau_proto::ContextRole::User,
                        content: vec![tau_proto::ContentPart::Text {
                            text: "history".to_owned(),
                        }],
                        phase: None,
                        responses_raw_json: None,
                    })],
                }),
                tau_proto::ContextBlock::UserInput(tau_proto::UserInputBlock {
                    items: vec![tau_proto::ContextItem::CompactionTrigger],
                }),
            ],
        },
        tools: Vec::new(),
        tools_ref: None,
        local_summary_continuation: Vec::new(),
        summary_time: None,
        hosted_tools: Vec::new(),
        model: tau_proto::ModelId::new(tau_proto::ProviderName::new("local"), model.id.clone()),
        model_params: tau_proto::ModelParams::default(),
        tool_choice: tau_proto::ToolChoice::None,
        originator: tau_proto::PromptOriginator::User,
        ctx_id: None,
        compaction: None,
        operation: tau_proto::PromptOperation::StandaloneCompaction,
    }
}

/// Explicit compatible-model prices validate as fixed-point decimals and
/// publish unchanged into provider model metadata.
#[test]
fn estimated_cost_prices_validate_and_publish() {
    let model: ChatCompletionsModel = serde_json::from_value(serde_json::json!({
        "id": "priced",
        "context_window": 4096,
        "est_uncached_input_cost_1m_usd": "2.5",
        "est_cached_input_cost_1m_usd": "0.25",
        "est_output_cost_1m_usd": 15
    }))
    .expect("priced model");
    let provider = ChatCompletionsProvider {
        models: vec![model],
        ..ChatCompletionsProvider::default()
    };

    let published = models_for_provider(&tau_proto::ProviderName::new("remote"), &provider);
    let rates = published[0].estimated_api_cost_rates();
    assert_eq!(rates.uncached_input.as_micro_usd(), 2_500_000);
    assert_eq!(rates.cached_input.as_micro_usd(), 250_000);
    assert_eq!(rates.output.as_micro_usd(), 15_000_000);

    for invalid in [
        serde_json::json!({
            "id": "negative",
            "est_uncached_input_cost_1m_usd": -1
        }),
        serde_json::json!({
            "id": "malformed",
            "est_output_cost_1m_usd": "free"
        }),
    ] {
        let error =
            serde_json::from_value::<ChatCompletionsModel>(invalid).expect_err("invalid price");
        assert!(error.to_string().contains("estimated USD price"));
    }
}

/// Unpriced compatible/local models resolve all categories through the
/// universal GPT-5.6 equivalent rather than presenting unavailable or free
/// pricing.
#[test]
fn unpriced_local_model_uses_central_fallback() {
    let provider = ChatCompletionsProvider {
        models: vec![ChatCompletionsModel {
            extra_body: Default::default(),
            effort_overrides: Default::default(),
            id: ModelName::new("local-free"),
            display_name: None,
            context_window: tau_proto::TokenCount::new(4096),
            max_input_tokens: None,
            max_output_tokens: None,
            compat: None,
            tags: Vec::new(),
            hosted_tool_capabilities: Vec::new(),
            supported_tool_types: vec![tau_proto::ToolType::Function],
            input_modalities: Vec::new(),
            tool_result_modalities: Vec::new(),
            image_limits: None,
            supports_parallel_tool_calls: true,
            local_summary_compaction: None,
            cache_contract: None,
            est_uncached_input_cost_1m_usd: None,
            est_cached_input_cost_1m_usd: None,
            est_cache_write_input_cost_1m_usd: None,
            est_output_cost_1m_usd: None,
            est_cache_storage_cost_1m_token_hour_usd: None,
        }],
        ..ChatCompletionsProvider::default()
    };

    let published = models_for_provider(&tau_proto::ProviderName::new("local"), &provider);

    assert_eq!(
        published[0].estimated_api_cost_rates(),
        tau_proto::ESTIMATED_API_COST_FALLBACK
    );
}

/// Each omitted price category falls back independently without replacing an
/// explicit category from the profile.
#[test]
fn partially_priced_model_uses_per_category_fallbacks() {
    let model: ChatCompletionsModel = serde_json::from_value(serde_json::json!({
        "id": "partial",
        "context_window": 4096,
        "est_cached_input_cost_1m_usd": "0.25"
    }))
    .expect("partially priced model");
    let provider = ChatCompletionsProvider {
        models: vec![model],
        ..ChatCompletionsProvider::default()
    };

    let published = models_for_provider(&tau_proto::ProviderName::new("remote"), &provider);
    let rates = published[0].estimated_api_cost_rates();

    assert_eq!(
        rates.uncached_input,
        tau_proto::ESTIMATED_API_COST_FALLBACK.uncached_input
    );
    assert_eq!(rates.cached_input.as_micro_usd(), 250_000);
    assert_eq!(rates.output, tau_proto::ESTIMATED_API_COST_FALLBACK.output);
}

/// Public GPT-6.1/6.2 Chat Completions must not advertise default Function
/// tools; Responses is the supported tool route. Proxies retain their contract.
#[test]
fn gpt_6_1_public_chat_completions_has_no_tools() {
    for model_id in [
        "gpt-6.1-sol",
        "gpt-6.1-terra",
        "gpt-6.2-astra",
        "gpt-6.2-sol",
    ] {
        for (base_url, tools_supported) in [
            ("https://api.openai.com/v1", false),
            ("https://api.openai.com/v1/", false),
            ("https://proxy.example/v1", true),
        ] {
            let model = serde_json::from_value(serde_json::json!({"id": model_id})).expect("model");
            let provider = ChatCompletionsProvider {
                base_url: base_url.into(),
                models: vec![model],
                ..ChatCompletionsProvider::default()
            };
            let models = models_for_provider(&tau_proto::ProviderName::new("openai"), &provider);
            assert_eq!(!models[0].supported_tool_types.is_empty(), tools_supported);
            assert_eq!(models[0].supports_parallel_tool_calls, tools_supported);
            assert!(models[0].hosted_tool_capabilities.is_empty());
        }
    }
}

/// Known compatible model ids without explicit profile prices resolve the
/// conservative peak pricing instead of the central GPT-5.5-equivalent
/// fallback.
#[test]
fn known_model_without_explicit_prices_uses_builtin_default() {
    let provider = ChatCompletionsProvider {
        models: vec![ChatCompletionsModel {
            extra_body: Default::default(),
            effort_overrides: Default::default(),
            id: ModelName::new("deepseek-v4-flash"),
            display_name: None,
            context_window: tau_proto::TokenCount::new(4096),
            max_input_tokens: None,
            max_output_tokens: None,
            compat: None,
            tags: Vec::new(),
            hosted_tool_capabilities: Vec::new(),
            supported_tool_types: vec![tau_proto::ToolType::Function],
            input_modalities: Vec::new(),
            tool_result_modalities: Vec::new(),
            image_limits: None,
            supports_parallel_tool_calls: true,
            local_summary_compaction: None,
            cache_contract: None,
            est_uncached_input_cost_1m_usd: None,
            est_cached_input_cost_1m_usd: None,
            est_cache_write_input_cost_1m_usd: None,
            est_output_cost_1m_usd: None,
            est_cache_storage_cost_1m_token_hour_usd: None,
        }],
        ..ChatCompletionsProvider::default()
    };

    let published = models_for_provider(&tau_proto::ProviderName::new("deepseek"), &provider);
    let rates = published[0].estimated_api_cost_rates();

    assert_eq!(rates.uncached_input.as_micro_usd(), 300_000);
    assert_eq!(rates.cached_input.as_micro_usd(), 6_000);
    assert_eq!(rates.output.as_micro_usd(), 1_200_000);
}

/// Explicit profile prices override the built-in default pricing for the same
/// model id.
#[test]
fn explicit_profile_prices_override_builtin_defaults() {
    let model: ChatCompletionsModel = serde_json::from_value(serde_json::json!({
        "id": "deepseek-v4-flash",
        "context_window": 4096,
        "est_uncached_input_cost_1m_usd": "1.5",
        "est_cached_input_cost_1m_usd": "0.05",
        "est_output_cost_1m_usd": "3"
    }))
    .expect("priced deepseek model");
    let provider = ChatCompletionsProvider {
        models: vec![model],
        ..ChatCompletionsProvider::default()
    };

    let published = models_for_provider(&tau_proto::ProviderName::new("deepseek"), &provider);
    let rates = published[0].estimated_api_cost_rates();

    assert_eq!(rates.uncached_input.as_micro_usd(), 1_500_000);
    assert_eq!(rates.cached_input.as_micro_usd(), 50_000);
    assert_eq!(rates.output.as_micro_usd(), 3_000_000);
}

/// Omitted profile categories on a known model id fall back to the built-in
/// default per category, never to the central GPT-5.5-equivalent fallback.
#[test]
fn partial_profile_prices_keep_builtin_defaults_for_omitted_categories() {
    let model: ChatCompletionsModel = serde_json::from_value(serde_json::json!({
        "id": "deepseek-v4-flash",
        "context_window": 4096,
        "est_output_cost_1m_usd": "9"
    }))
    .expect("partially priced deepseek model");
    let provider = ChatCompletionsProvider {
        models: vec![model],
        ..ChatCompletionsProvider::default()
    };

    let published = models_for_provider(&tau_proto::ProviderName::new("deepseek"), &provider);
    let rates = published[0].estimated_api_cost_rates();

    assert_eq!(rates.uncached_input.as_micro_usd(), 300_000);
    assert_eq!(rates.cached_input.as_micro_usd(), 6_000);
    assert_eq!(rates.output.as_micro_usd(), 9_000_000);
}

/// Ensures an explicit false publication capability survives serialization
/// independently from request-field compatibility.
#[test]
fn parallel_capability_false_is_independent_from_request_compatibility() {
    let provider = ChatCompletionsProvider {
        models: vec![ChatCompletionsModel {
            extra_body: Default::default(),
            effort_overrides: Default::default(),
            id: ModelName::new("serial-tools"),
            display_name: None,
            context_window: tau_proto::TokenCount::new(4096),
            max_input_tokens: None,
            max_output_tokens: None,
            compat: Some(ChatCompletionsCompat {
                parallel_tool_calls: true,
                ..ChatCompletionsCompat::default()
            }),
            tags: Vec::new(),
            hosted_tool_capabilities: Vec::new(),
            supported_tool_types: vec![tau_proto::ToolType::Function],
            input_modalities: Vec::new(),
            tool_result_modalities: Vec::new(),
            image_limits: None,
            supports_parallel_tool_calls: false,
            local_summary_compaction: None,
            cache_contract: None,
            est_uncached_input_cost_1m_usd: Default::default(),
            est_cached_input_cost_1m_usd: Default::default(),
            est_cache_write_input_cost_1m_usd: Default::default(),
            est_output_cost_1m_usd: Default::default(),
            est_cache_storage_cost_1m_token_hour_usd: None,
        }],
        ..ChatCompletionsProvider::default()
    };
    let published = models_for_provider(&tau_proto::ProviderName::new("local"), &provider);
    assert!(!published[0].supports_parallel_tool_calls);
    assert!(
        provider.models[0]
            .compat
            .as_ref()
            .expect("model compatibility")
            .parallel_tool_calls
    );
    assert_eq!(
        serde_json::to_value(&provider.models[0]).expect("model")["supports_parallel_tool_calls"],
        false
    );
}

/// Proves an operator-declared generic cache contract reaches transient model
/// metadata without deriving identity or lifecycle state from response samples.
#[test]
fn model_publishes_configured_runtime_cache_contract() {
    let model: ChatCompletionsModel = serde_json::from_value(serde_json::json!({
        "id": "cache-aware",
        "cache_contract": {
            "kind": "automatic_prefix",
            "ttl": {"kind": "sliding_known", "seconds": 300},
            "renewal": "read",
            "output_floor": "zero",
            "quota": {
                "requests": "counts_fully",
                "read_tokens": "exempt",
                "write_tokens": "counts_fully",
                "output_tokens": "exempt"
            },
            "privacy": {
                "storage": "volatile_memory",
                "zero_data_retention": "compatible",
                "data_residency": "preserves_route_policy",
                "manual_deletion": "unavailable"
            }
        }
    }))
    .expect("cache-aware model");
    let provider = ChatCompletionsProvider {
        models: vec![model],
        ..ChatCompletionsProvider::default()
    };

    let policy = models_for_provider(&tau_proto::ProviderName::new("generic"), &provider)[0]
        .cache_policy
        .expect("published cache policy");
    assert_eq!(policy.prefix_identity_version.get(), 1);
    assert!(matches!(
        policy.ttl,
        tau_proto::ProviderCacheTtl::SlidingKnown { seconds } if seconds.get() == 300
    ));
}

/// Proves a serialized generic Chat Completions profile decodes an opaque
/// externally managed cache reference while publishing Gemini explicit-object
/// policy and token-hour pricing without exposing that reference as model
/// state.
#[test]
fn gemini_explicit_object_profile_publishes_policy_without_lifecycle_state() {
    let provider: ChatCompletionsProvider = serde_json::from_value(serde_json::json!({
        "extra_body": {
            "cached_content": "cachedContents/external-owner-object"
        },
        "models": [
            {
                "id": "gemini-2.5-flash-explicit",
                "cache_contract": {
                    "kind": "explicit_object",
                    "ttl": {"kind": "fixed", "seconds": 3600},
                    "renewal": "patch_expiry",
                    "output_floor": "zero",
                    "quota": {
                        "requests": "unknown",
                        "read_tokens": "unknown",
                        "write_tokens": "unknown",
                        "output_tokens": "unknown"
                    },
                    "privacy": {
                        "storage": "named_provider_object",
                        "zero_data_retention": "incompatible",
                        "data_residency": "provider_specific",
                        "manual_deletion": "unavailable"
                    }
                },
                "est_cache_storage_cost_1m_token_hour_usd": "1"
            },
            {
                "id": "gemini-2.5-flash-implicit",
                "cache_contract": {
                    "kind": "automatic_prefix",
                    "ttl": {"kind": "unknown"},
                    "renewal": "unsupported",
                    "output_floor": "unknown",
                    "quota": {
                        "requests": "unknown",
                        "read_tokens": "unknown",
                        "write_tokens": "unknown",
                        "output_tokens": "unknown"
                    },
                    "privacy": {
                        "storage": "unknown",
                        "zero_data_retention": "unknown",
                        "data_residency": "unknown",
                        "manual_deletion": "unavailable"
                    }
                }
            }
        ]
    }))
    .expect("Gemini explicit object profile");

    assert_eq!(
        provider.extra_body["cached_content"],
        serde_json::json!("cachedContents/external-owner-object")
    );
    let published = models_for_provider(&tau_proto::ProviderName::new("generic-gemini"), &provider);
    let explicit_model = published.first().expect("published explicit model");
    let policy = explicit_model.cache_policy.expect("published cache policy");
    assert_eq!(
        (
            policy.kind,
            policy.renewal,
            policy.output_floor,
            policy.privacy.storage,
            policy.privacy.manual_deletion,
        ),
        (
            tau_proto::ProviderCacheKind::ExplicitObject,
            tau_proto::ProviderCacheRenewal::PatchExpiry,
            tau_proto::ProviderCacheOutputFloor::Zero,
            tau_proto::ProviderCacheStorageMode::NamedProviderObject,
            tau_proto::ProviderCacheDeletionAvailability::Unavailable,
        )
    );
    assert!(matches!(
        policy.ttl,
        tau_proto::ProviderCacheTtl::Fixed { seconds } if seconds.get() == 3_600
    ));
    assert_eq!(
        policy.quota,
        tau_proto::ProviderCacheQuotaAccounting {
            requests: tau_proto::ProviderCacheQuotaCharge::Unknown,
            read_tokens: tau_proto::ProviderCacheQuotaCharge::Unknown,
            write_tokens: tau_proto::ProviderCacheQuotaCharge::Unknown,
            output_tokens: tau_proto::ProviderCacheQuotaCharge::Unknown,
        }
    );
    assert_eq!(
        (
            policy.privacy.zero_data_retention,
            policy.privacy.data_residency,
        ),
        (
            tau_proto::ProviderCacheZeroDataRetentionCompatibility::Incompatible,
            tau_proto::ProviderCacheDataResidencyEffect::ProviderSpecific,
        )
    );
    assert_eq!(
        explicit_model
            .est_cache_storage_cost_1m_token_hour_usd
            .expect("published storage price")
            .as_micro_usd(),
        1_000_000
    );
    let serialized =
        serde_json::to_value(explicit_model).expect("serialize published explicit model");
    assert!(
        !serialized.to_string().contains("external-owner-object"),
        "runtime model metadata must not carry the configured object reference"
    );
    let implicit_policy = published
        .get(1)
        .expect("published implicit model")
        .cache_policy
        .expect("published implicit policy");
    assert_eq!(
        (
            implicit_policy.kind,
            implicit_policy.ttl,
            implicit_policy.renewal,
            implicit_policy.output_floor,
        ),
        (
            tau_proto::ProviderCacheKind::AutomaticPrefix,
            tau_proto::ProviderCacheTtl::Unknown,
            tau_proto::ProviderCacheRenewal::Unsupported,
            tau_proto::ProviderCacheOutputFloor::Unknown,
        )
    );
}

/// Proves the generic Chat Completions config owner keeps explicit and implicit
/// breakpoints independent from their common 30-minute lifetime while
/// publishing GPT-5.6's documented sliding read-renewal contract.
#[test]
fn openai_model_configs_publish_distinct_cache_policies() {
    let gpt_5_6: ChatCompletionsModel = serde_json::from_value(serde_json::json!({
        "id": "gpt-5.6-sol",
        "compat": {
            "cache_usage": "open_ai",
            "openai_prompt_cache": {
                "key": "agent",
                "options": {
                    "mode": "explicit",
                    "ttl": "30m",
                    "boundary": "system_prompt"
                }
            }
        },
        "cache_contract": {
            "kind": "explicit_breakpoint",
            "ttl": {"kind": "sliding_known", "seconds": 1800},
            "renewal": "read",
            "output_floor": "unknown",
            "quota": {
                "requests": "unknown",
                "read_tokens": "unknown",
                "write_tokens": "unknown",
                "output_tokens": "unknown"
            },
            "privacy": {
                "storage": "unknown",
                "zero_data_retention": "unknown",
                "data_residency": "unknown",
                "manual_deletion": "unavailable"
            }
        },
        "est_uncached_input_cost_1m_usd": "5",
        "est_cached_input_cost_1m_usd": "0.50",
        "est_cache_write_input_cost_1m_usd": "6.25"
    }))
    .expect("GPT-5.6 explicit cache model");
    let older: ChatCompletionsModel = serde_json::from_value(serde_json::json!({
        "id": "gpt-5.5",
        "compat": {
            "openai_prompt_cache": {
                "key": "agent",
                "options": {
                    "mode": "implicit",
                    "ttl": "30m"
                }
            }
        },
        "cache_contract": {
            "kind": "automatic_prefix",
            "ttl": {"kind": "unknown"},
            "renewal": "unsupported",
            "output_floor": "unknown",
            "quota": {
                "requests": "unknown",
                "read_tokens": "unknown",
                "write_tokens": "unknown",
                "output_tokens": "unknown"
            },
            "privacy": {
                "storage": "unknown",
                "zero_data_retention": "unknown",
                "data_residency": "unknown",
                "manual_deletion": "unavailable"
            }
        }
    }))
    .expect("older automatic cache model");
    assert!(matches!(
        gpt_5_6
            .compat
            .as_ref()
            .expect("GPT-5.6 compatibility")
            .openai_prompt_cache
            .expect("GPT-5.6 cache request control")
            .options,
        OpenAiPromptCacheOptions::Explicit { .. }
    ));
    assert!(matches!(
        older
            .compat
            .as_ref()
            .expect("older compatibility")
            .openai_prompt_cache
            .expect("older cache request control")
            .options,
        OpenAiPromptCacheOptions::Implicit { .. }
    ));

    let provider = ChatCompletionsProvider {
        models: vec![gpt_5_6, older],
        ..ChatCompletionsProvider::default()
    };
    let published = models_for_provider(&tau_proto::ProviderName::new("openai"), &provider);
    let gpt_5_6 = &published[0];
    let gpt_policy = gpt_5_6.cache_policy.expect("published GPT-5.6 policy");
    assert_eq!(
        gpt_policy.kind,
        tau_proto::ProviderCacheKind::ExplicitBreakpoint
    );
    assert!(matches!(
        gpt_policy.ttl,
        tau_proto::ProviderCacheTtl::SlidingKnown { seconds } if seconds.get() == 1_800
    ));
    assert_eq!(gpt_policy.renewal, tau_proto::ProviderCacheRenewal::Read);
    assert_eq!(
        (
            gpt_5_6
                .est_uncached_input_cost_1m_usd
                .expect("published uncached price")
                .as_micro_usd(),
            gpt_5_6
                .est_cached_input_cost_1m_usd
                .expect("published cache-read price")
                .as_micro_usd(),
            gpt_5_6
                .est_cache_write_input_cost_1m_usd
                .expect("published cache-write price")
                .as_micro_usd(),
        ),
        (5_000_000, 500_000, 6_250_000)
    );

    let older_policy = published[1]
        .cache_policy
        .expect("published older-model policy");
    assert_eq!(
        older_policy.kind,
        tau_proto::ProviderCacheKind::AutomaticPrefix
    );
    assert_eq!(older_policy.ttl, tau_proto::ProviderCacheTtl::Unknown);
    assert_eq!(
        older_policy.renewal,
        tau_proto::ProviderCacheRenewal::Unsupported
    );
}

/// Chat Completions must reject retired retention and boundaries that disagree
/// with the selected cache mode before publishing a route.
#[test]
fn openai_prompt_cache_profile_rejects_retired_and_mismatched_controls() {
    for cache in [
        serde_json::json!({"key": "agent", "retention": "24h"}),
        serde_json::json!({"key": "agent", "retention": null}),
        serde_json::json!({"key": "agent", "options": {
            "mode": "implicit", "ttl": "30m", "boundary": "system_prompt"
        }}),
        serde_json::json!({"key": "agent", "options": {
            "mode": "explicit", "ttl": "30m"
        }}),
    ] {
        let error = serde_json::from_value::<ChatCompletionsModel>(serde_json::json!({
            "id": "test-model",
            "compat": {"openai_prompt_cache": cache}
        }))
        .expect_err("invalid prompt-cache configuration");
        assert!(
            error.to_string().contains("openai_prompt_cache"),
            "cache validation must name the invalid configuration: {error}"
        );
    }
}

/// Ensures the extension-owned sampler preserves the successful append-only
/// event cadence: first semantic output immediately, later output batched,
/// and an immediate terminal flush with chained stats.
#[test]
fn successful_sampling_preserves_delta_and_stats_order() {
    let prompt = crate::openai_tests::prompt();
    let apid = prompt.agent_prompt_id.clone();
    let started_at = path_std_time::Instant::now();
    let mut sampler = ResponseSampler::new();
    sampler.started_at = started_at;
    sampler.latest_items = vec![assistant_message(0, "hel")];
    sampler.latest_bytes = 3;
    let mut bytes = Vec::new();
    {
        let mut writer = tau_proto::PeerOutputWriter::new(&mut bytes);
        sampler.emit_at(&apid, &prompt, &mut writer, started_at, false);
        sampler.latest_items = vec![assistant_message(0, "hello")];
        sampler.latest_bytes = 5;
        sampler.emit_at(
            &apid,
            &prompt,
            &mut writer,
            started_at + RESPONSE_UPDATE_INTERVAL / 2,
            false,
        );
        sampler.emit_at(
            &apid,
            &prompt,
            &mut writer,
            started_at + RESPONSE_UPDATE_INTERVAL / 2,
            true,
        );
    }
    let frames = decode_frames(&bytes);
    assert_eq!(frames.len(), 2);
    let updates = frames
        .into_iter()
        .map(|frame| {
            let tau_proto::HarnessInputMessage::Emit(emit) = frame else {
                panic!("expected emitted provider update");
            };
            let tau_proto::Event::ProviderResponseUpdatedReported(update) = *emit.event else {
                panic!("expected provider response update");
            };
            update
        })
        .collect::<Vec<_>>();
    assert_eq!(
        updates[0].deltas,
        vec![tau_proto::ProviderResponseTextDelta::Message {
            output_index: 0,
            text: "hel".to_owned(),
            phase: None,
        }]
    );
    assert_eq!(
        updates[1].deltas,
        vec![tau_proto::ProviderResponseTextDelta::Message {
            output_index: 0,
            text: "lo".to_owned(),
            phase: None,
        }]
    );
    let first = updates[0].response_stats.expect("first stats");
    let terminal = updates[1].response_stats.expect("terminal stats");
    assert_eq!(first.previous.response_bytes_received, 0);
    assert_eq!(first.current.response_bytes_received, 3);
    assert_eq!(terminal.previous, first.current);
    assert_eq!(terminal.current.response_bytes_received, 5);
}

/// Ensures late materialization of an earlier tool slot cannot shift and
/// duplicate text already emitted at its stable backend index.
#[test]
fn stable_output_indices_prevent_duplicate_text_after_late_tool_metadata() {
    let mut sampler = ResponseSampler::new();
    sampler.latest_items = vec![assistant_message(1, "hello")];
    assert_eq!(sampler.deltas().len(), 1);
    sampler.latest_items = vec![
        tau_provider_chat_completions::AttemptOutputItem {
            output_index: 0,
            display_generation: Default::default(),
            item: tau_proto::ContextItem::ToolCall(tau_proto::ToolCallItem {
                call_id: "call-1".into(),
                name: tau_proto::ToolName::new("lookup"),
                tool_type: tau_proto::ToolType::Function,
                arguments: tau_proto::CborValue::Map(Vec::new()),
                raw_arguments_json: Some("{}".to_owned()),
                responses_envelope: None,
            }),
        },
        assistant_message(1, "hello"),
    ];
    assert!(sampler.deltas().is_empty());
}

/// Ensures content-free tool progress still publishes response-byte stats
/// without fabricating text deltas.
#[test]
fn stats_only_tool_bytes_emit_without_text_delta() {
    let prompt = crate::openai_tests::prompt();
    let mut sampler = ResponseSampler::new();
    sampler.latest_bytes = 17;
    let mut bytes = Vec::new();
    {
        let mut writer = tau_proto::PeerOutputWriter::new(&mut bytes);
        sampler.emit_at(
            &prompt.agent_prompt_id,
            &prompt,
            &mut writer,
            sampler.started_at,
            false,
        );
    }
    let updates = decode_updates(&bytes);
    assert_eq!(updates.len(), 1);
    assert!(updates[0].deltas.is_empty());
    assert_eq!(
        updates[0]
            .response_stats
            .expect("stats")
            .current
            .response_bytes_received,
        17
    );
}

/// Ensures a due zero-byte elapsed sample is emitted and later first bytes
/// bypass the next cadence deadline exactly once.
#[test]
fn due_zero_bytes_then_first_bytes_after_idle_preserve_cadence() {
    let prompt = crate::openai_tests::prompt();
    let started_at = path_std_time::Instant::now();
    let mut sampler = ResponseSampler::new();
    sampler.started_at = started_at;
    let mut bytes = Vec::new();
    {
        let mut writer = tau_proto::PeerOutputWriter::new(&mut bytes);
        sampler.emit_at(
            &prompt.agent_prompt_id,
            &prompt,
            &mut writer,
            started_at + RESPONSE_UPDATE_INTERVAL,
            false,
        );
        sampler.latest_bytes = 5;
        sampler.emit_at(
            &prompt.agent_prompt_id,
            &prompt,
            &mut writer,
            started_at + RESPONSE_UPDATE_INTERVAL + RESPONSE_UPDATE_INTERVAL / 2,
            false,
        );
    }
    let updates = decode_updates(&bytes);
    assert_eq!(updates.len(), 2);
    assert_eq!(
        updates[0]
            .response_stats
            .as_ref()
            .expect("zero stats")
            .current
            .response_bytes_received,
        0
    );
    assert_eq!(
        updates[1]
            .response_stats
            .as_ref()
            .expect("first bytes")
            .current
            .response_bytes_received,
        5
    );
}

/// Ensures reasoning and message deltas retain independent stable indices, and
/// non-prefix provider corrections are not re-emitted as duplicate text.
#[test]
fn reasoning_multi_index_and_non_prefix_correction_are_stable() {
    let mut sampler = ResponseSampler::new();
    sampler.latest_items = vec![
        assistant_message(1, "hello"),
        tau_provider_chat_completions::AttemptOutputItem {
            output_index: 3,
            display_generation: Default::default(),
            item: tau_proto::ContextItem::ReasoningText(tau_proto::ReasoningTextItem {
                kind: tau_proto::ReasoningTextKind::Full,
                text: "why".to_owned(),
            }),
        },
    ];
    let first = sampler.deltas();
    assert_eq!(first.len(), 2);
    let replacement = assistant_message(1, "no");
    sampler.latest_items = vec![
        replacement,
        tau_provider_chat_completions::AttemptOutputItem {
            output_index: 3,
            display_generation: Default::default(),
            item: tau_proto::ContextItem::ReasoningText(tau_proto::ReasoningTextItem {
                kind: tau_proto::ReasoningTextKind::Full,
                text: "why now".to_owned(),
            }),
        },
    ];
    assert_eq!(
        sampler.deltas(),
        vec![tau_proto::ProviderResponseTextDelta::ReasoningText {
            output_index: 3,
            kind: tau_proto::ReasoningTextKind::Full,
            text: " now".to_owned(),
        }]
    );
}

fn assistant_message(
    output_index: u32,
    text: &str,
) -> tau_provider_chat_completions::AttemptOutputItem {
    tau_provider_chat_completions::AttemptOutputItem {
        output_index,
        display_generation: Default::default(),
        item: tau_proto::ContextItem::Message(tau_proto::MessageItem {
            provider_content: Vec::new(),
            role: tau_proto::ContextRole::Assistant,
            content: vec![tau_proto::ContentPart::Text {
                text: text.to_owned(),
            }],
            phase: None,
            responses_raw_json: None,
        }),
    }
}

fn decode_frames(bytes: &[u8]) -> Vec<tau_proto::HarnessInputMessage> {
    let mut reader = tau_proto::HarnessInputReader::new(path_std_io::BufReader::new(bytes));
    let mut frames = Vec::new();
    while let Some(frame) = reader.read_message().expect("decode frame") {
        frames.push(frame);
    }
    frames
}

fn decode_updates(bytes: &[u8]) -> Vec<tau_proto::ProviderResponseUpdated> {
    decode_frames(bytes)
        .into_iter()
        .map(|frame| {
            let tau_proto::HarnessInputMessage::Emit(emit) = frame else {
                panic!("expected emitted update");
            };
            let tau_proto::Event::ProviderResponseUpdatedReported(update) = *emit.event else {
                panic!("expected provider response update");
            };
            update
        })
        .collect()
}

/// Explicit compatibility must not permit a global override that would also
/// constrain tool calls or compaction.
#[test]
fn json_schema_rejects_colliding_model_or_provider_settings() {
    for profile in [
        serde_json::json!({"compat":{"json_schema":true},"extra_body":{"response_format":{}}}),
        serde_json::json!({"compat":{"json_schema":true},"models":[{"id":"local","extra_body":{"response_format":{}}}]}),
        serde_json::json!({"extra_body":{"response_format":{}},"models":[{"id":"local","compat":{"json_schema":true}}]}),
    ] {
        let provider: ChatCompletionsProvider = serde_json::from_value(profile).expect("profile");
        assert_eq!(
            provider.validate(),
            Err("json_schema conflicts with extra_body.response_format")
        );
    }
}

/// A matching model name and free-form profile tags cannot opt into Codex
/// audio.
#[test]
fn audio_tags_cannot_enable_chat_completions_audio() {
    let provider: ChatCompletionsProvider = serde_json::from_value(serde_json::json!({
        "tags":[tau_proto::AUDIO_RESULTS_TAG],
        "models":[{"id":"gpt-6.3-astra","tags":[tau_proto::AUDIO_RESULTS_TAG]}]
    }))
    .expect("profile");
    let models = models_for_provider(&tau_proto::ProviderName::new("local"), &provider);
    assert!(
        !models[0]
            .tags
            .iter()
            .any(|tag| tag.as_str() == tau_proto::AUDIO_RESULTS_TAG)
    );
}

#[test]
fn scheme_exec_grammar_requires_effective_compat() {
    let provider: ChatCompletionsProvider = serde_json::from_value(serde_json::json!({
        "tags":[tau_proto::SCHEME_EXEC_GRAMMAR_TAG],
        "compat":{"scheme_exec_grammar":true},
        "models":[{"id":"qwen4:35b-a3b"},{"id":"baseline","compat":{}},{"id":"none","supported_tool_types":[]}]
    })).expect("profile");
    let models = models_for_provider(&tau_proto::ProviderName::new("local"), &provider);
    assert_eq!(
        models
            .iter()
            .map(|model| model
                .tags
                .iter()
                .filter(|tag| tag.as_str() == tau_proto::SCHEME_EXEC_GRAMMAR_TAG)
                .count())
            .collect::<Vec<_>>(),
        [1, 0, 0]
    );
    for profile in [
        serde_json::json!({"extra_body":{"tool_argument_grammars":[]}}),
        serde_json::json!({"models":[{"id":"local","extra_body":{"tool_argument_grammars":[]}}]}),
        serde_json::json!({"models":[{"id":"local","effort_overrides":{"high":{"extra_body":{"tool_argument_grammars":[]}}}}]}),
    ] {
        let provider: ChatCompletionsProvider = serde_json::from_value(profile).expect("profile");
        assert_eq!(
            provider.validate(),
            Err("tool_argument_grammars is reserved; use compat.scheme_exec_grammar")
        );
    }
}
