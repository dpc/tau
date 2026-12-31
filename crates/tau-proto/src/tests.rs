use std::time::Duration;
use std::{collections as path_std_collections, io as path_std_io, path as path_std_path};

use ciborium::value as path_ciborium_value;

use super::*;

/// A 29.2 peer can decode the source of 29.3 timer facts without knowing
/// which envelope a new harness uses to present them.
#[test]
fn timer_prompt_source_is_compatible_with_29_2() {
    #[derive(Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
    #[serde(rename_all = "snake_case")]
    enum LegacySource {
        Extension { name: ExtensionName },
    }

    let name = ExtensionName::parse("std-utils").expect("publisher");
    let current = PromptSubmissionSource::Extension {
        name: name.clone(),
        timer_fired: true,
    };
    let legacy = LegacySource::Extension { name: name.clone() };
    let mut bytes = Vec::new();
    ciborium::into_writer(&current, &mut bytes).expect("current source");
    assert_eq!(
        ciborium::from_reader::<LegacySource, _>(bytes.as_slice()).expect("legacy read"),
        legacy
    );
    bytes.clear();
    ciborium::into_writer(&legacy, &mut bytes).expect("legacy source");
    assert_eq!(
        ciborium::from_reader::<PromptSubmissionSource, _>(bytes.as_slice()).expect("current read"),
        PromptSubmissionSource::Extension {
            name,
            timer_fired: false,
        }
    );
}

/// Older queue frames omit the retention bit; only an explicitly marked slot
/// should survive the user-cancel queue cut.
#[test]
fn queued_prompt_retention_defaults_false_on_wire() {
    let ordinary = AgentPromptQueued {
        agent_id: agent_id("worker"),
        text: "ordinary internal work".to_owned(),
        message_class: PromptMessageClass::Internal,
        retain_on_user_cancel: false,
    };
    let json = serde_json::to_value(&ordinary).expect("encode ordinary queue frame");
    assert!(json.get("retain_on_user_cancel").is_none());
    assert_eq!(
        serde_json::from_value::<AgentPromptQueued>(json).expect("decode without retention bit"),
        ordinary
    );

    let retained = AgentPromptQueued {
        retain_on_user_cancel: true,
        ..ordinary.clone()
    };
    for frame in [ordinary, retained] {
        let mut bytes = Vec::new();
        ciborium::into_writer(&frame, &mut bytes).expect("encode queue frame");
        assert_eq!(
            ciborium::from_reader::<AgentPromptQueued, _>(bytes.as_slice())
                .expect("decode queue frame"),
            frame
        );
    }
}

/// Ordinary prompts have no summary transaction; omission must remain semantic
/// absence rather than forcing callers to invent an admission clock.
#[test]
fn ordinary_prompt_omits_summary_time() {
    let prompt = representative_events()
        .into_iter()
        .find_map(|event| match event {
            Event::AgentPromptCreated(prompt) => Some(prompt),
            _ => None,
        })
        .expect("ordinary prompt");
    let value = serde_json::to_value(&prompt).expect("JSON");
    assert!(value.get("summary_time").is_none());
    assert_eq!(
        serde_json::from_value::<AgentPromptCreated>(value).expect("decode"),
        prompt
    );
    let mut bytes = Vec::new();
    ciborium::into_writer(&prompt, &mut bytes).expect("CBOR");
    assert_eq!(
        ciborium::from_reader::<AgentPromptCreated, _>(bytes.as_slice()).expect("decode"),
        prompt
    );
}

/// Continuation clocks are a required transient wire key, while explicit zero
/// still represents historical unknown time in JSON and CBOR.
#[test]
fn local_summary_continuation_requires_clock_on_wire() {
    for recorded_at in [
        UnixMicros::default(),
        UnixMicros::new(1_700_000_000_000_000),
    ] {
        let step = LocalSummaryContinuationStep {
            recorded_at,
            response: AssistantResponseBlock {
                provider_response_id: None,
                backend: None,
                output_items: Vec::new(),
                usage: None,
            },
            steer: local_summary_continuation_steer_at(recorded_at),
        };
        let mut value = serde_json::to_value(&step).expect("JSON");
        assert_eq!(
            serde_json::from_value::<LocalSummaryContinuationStep>(value.clone()).expect("decode"),
            step
        );
        let mut bytes = Vec::new();
        ciborium::into_writer(&step, &mut bytes).expect("CBOR");
        assert_eq!(
            ciborium::from_reader::<LocalSummaryContinuationStep, _>(bytes.as_slice())
                .expect("decode"),
            step
        );
        value.as_object_mut().expect("map").remove("recorded_at");
        assert!(serde_json::from_value::<LocalSummaryContinuationStep>(value.clone()).is_err());
        bytes.clear();
        ciborium::into_writer(&value, &mut bytes).expect("CBOR without clock");
        assert!(
            ciborium::from_reader::<LocalSummaryContinuationStep, _>(bytes.as_slice()).is_err()
        );
    }
}

/// CLI and canonical receives preserve all three advice choices in CBOR and
/// default missing advice without narrowing the MAX sentinel to milliseconds.
#[test]
fn agent_delivery_advice_roundtrips() {
    for delay in [
        None,
        Some(Duration::ZERO),
        Some(Duration::from_millis(501)),
        Some(Duration::MAX),
    ] {
        let request = HarnessInputMessage::CliMessage(CliMessageRequest {
            delivery_delay: delay,
            session_id: test_session_id("session"),
            recipient: ExternalAgentMessageRecipient::Exact(agent_id("agent-one")),
            message: "input".to_owned(),
            wait_response: false,
            response_schema: None,
        });
        let mut bytes = Vec::new();
        ciborium::into_writer(&request, &mut bytes).expect("encode CLI request");
        let decoded: HarnessInputMessage = ciborium::from_reader(bytes.as_slice()).expect("decode");
        assert_eq!(decoded, request);
        let mut receive: AgentMessageReceived = serde_json::from_value(serde_json::json!({
            "message_id": "message",
            "sender_id": "sender",
            "recipient_id": "agent-one",
            "message": "input"
        }))
        .expect("omitted advice");
        assert_eq!(receive.delivery_delay, None);
        receive.delivery_delay = delay;
        let event = Event::AgentMessageReceived(receive);
        assert_eq!(event.delivery_delay(), delay);
        let json = serde_json::to_value(&event).expect("JSON");
        assert_eq!(
            json["payload"].get("delivery_delay").is_some(),
            delay.is_some()
        );
        let mut bytes = Vec::new();
        ciborium::into_writer(&event, &mut bytes).expect("encode canonical receive");
        assert_eq!(
            ciborium::from_reader::<Event, _>(bytes.as_slice()).expect("decode"),
            event
        );
    }
}

/// Queued-prompt ingress must preserve exact finite and MAX advice in CBOR,
/// while omitted advice remains absent and decodes to source defaults.
#[test]
fn queued_prompt_delivery_advice_roundtrips() {
    for delay in [
        None,
        Some(Duration::ZERO),
        Some(Duration::from_millis(501)),
        Some(Duration::MAX),
    ] {
        for event in [
            Event::UiPromptSubmitted(UiPromptSubmitted {
                response_schema: None,
                delivery_delay: delay.map(UiPromptDelivery::Delay),
                session_id: test_session_id("session"),
                agent_id: agent_id("agent-one"),
                text: "input".to_owned(),
                literal: true,
                message_class: PromptMessageClass::User,
                originator: PromptOriginator::User,
                ctx_id: None,
            }),
            Event::ExtInternalPromptSubmitRequest(ExtInternalPromptSubmitRequest {
                delivery_delay: delay,
                agent_id: agent_id("agent-one"),
                content: InternalPromptContent::Notice(ContextNotice::builder("reminder")),
                ctx_id: None,
                activation_kind: None,
            }),
        ] {
            let json = serde_json::to_value(&event).expect("JSON");
            assert_eq!(
                json["payload"].get("delivery_delay").is_some(),
                delay.is_some()
            );
            let mut cbor = Vec::new();
            ciborium::into_writer(&event, &mut cbor).expect("CBOR");
            assert_eq!(
                ciborium::from_reader::<Event, _>(cbor.as_slice()).expect("decode"),
                event
            );
        }
    }
}

/// The UI-only queue policy roundtrips alongside the unchanged legacy duration
/// shape, rather than encoding quiescence as a magic duration.
#[test]
fn queued_prompt_quiescent_policy_roundtrips() {
    let prompt = UiPromptSubmitted {
        response_schema: None,
        delivery_delay: Some(UiPromptDelivery::Policy(
            UiPromptActivationPolicy::WhenQuiescent,
        )),
        session_id: test_session_id("session"),
        agent_id: agent_id("agent-one"),
        text: "queue this".into(),
        literal: true,
        message_class: PromptMessageClass::User,
        originator: PromptOriginator::User,
        ctx_id: None,
    };
    let json = serde_json::to_value(&prompt).expect("JSON");
    assert_eq!(json["delivery_delay"], "when_quiescent");
    assert_eq!(
        serde_json::from_value::<UiPromptSubmitted>(json).expect("decode"),
        prompt
    );
    let mut cbor = Vec::new();
    ciborium::into_writer(&prompt, &mut cbor).expect("CBOR");
    assert_eq!(
        ciborium::from_reader::<UiPromptSubmitted, _>(cbor.as_slice()).expect("decode"),
        prompt
    );
    assert_eq!(
        serde_json::to_value(UiPromptDelivery::Delay(Duration::from_millis(501)))
            .expect("duration"),
        serde_json::to_value(Duration::from_millis(501)).expect("legacy duration"),
    );
}

/// Optional CLI origin survives CBOR while an older derived receive schema
/// ignores it and continues observing the unchanged sender/body fields.
#[test]
fn cli_message_metadata_is_additive_for_legacy_observers() {
    /// Original mandatory message fields used by a protocol-10.3 observer.
    #[derive(serde::Deserialize)]
    struct LegacyReceived {
        /// Existing logical correlation.
        message_id: AgentMessageId,
        /// Existing opaque sender label.
        sender_id: AgentId,
        /// Existing recipient identity.
        recipient_id: AgentId,
        /// Existing unescaped body.
        message: String,
    }
    let received: AgentMessageReceived = serde_json::from_value(serde_json::json!({
        "message_id": "cli-test",
        "sender_id": "cli-caller",
        "recipient_id": "recipient",
        "message": "literal body",
        "cli_origin": {"final_response": {"recipient": "!cli-test"}}
    }))
    .expect("typed metadata");
    let mut encoded = Vec::new();
    ciborium::ser::into_writer(&received, &mut encoded).expect("encode");
    let replay: AgentMessageReceived =
        ciborium::de::from_reader(encoded.as_slice()).expect("replay");
    assert_eq!(received, replay);
    let legacy: LegacyReceived =
        ciborium::de::from_reader(encoded.as_slice()).expect("legacy observer");
    assert_eq!(legacy.message_id, received.message_id);
    assert_eq!(legacy.sender_id, received.sender_id);
    assert_eq!(legacy.recipient_id, received.recipient_id);
    assert_eq!(legacy.message, received.message.body());
}

/// Shared maintenance prefixes preserve hosted options in JSON and CBOR, while
/// omitted legacy fields retain the empty-hosted interpretation.
#[test]
fn prewarm_and_refresh_hosted_tools_roundtrip() {
    use std::num::NonZeroU32;

    let hosted = vec![HostedToolDefinition::WebSearch {
        access: ProviderWebSearchAccess::Cached,
        context_size: Some(WebSearchContextSize::High),
        allowed_domains: vec!["example.org".to_owned(), "example.net".to_owned()],
    }];
    let prefix = AgentPromptPrewarmRequested {
        agent_id: agent_id("agent"),
        session_id: test_session_id("session"),
        system_prompt: "system".to_owned(),
        context: PromptContext::default(),
        tools: Vec::new(),
        hosted_tools: hosted,
        model: Some("provider/model".parse().expect("model")),
        model_params: ModelParams::default(),
        tool_choice: ToolChoice::Auto,
        originator: PromptOriginator::User,
    };
    let refresh = AgentCacheRefreshRequested {
        refresh_id: ProviderCacheRefreshId::parse("pcr-00000000000000000000000000000001")
            .expect("refresh id"),
        prompt: prefix.clone(),
        stop_after_millis: NonZeroU32::new(1000).expect("nonzero"),
    };
    for event in [
        Event::AgentPromptPrewarmRequested(prefix.clone()),
        Event::AgentCacheRefreshRequested(refresh),
    ] {
        let json = serde_json::to_vec(&event).expect("encode JSON");
        assert_eq!(
            serde_json::from_slice::<Event>(&json).expect("decode JSON"),
            event
        );
        let mut cbor = Vec::new();
        ciborium::into_writer(&event, &mut cbor).expect("encode CBOR");
        assert_eq!(
            ciborium::from_reader::<Event, _>(&cbor[..]).expect("decode CBOR"),
            event
        );
    }
    let mut omitted = serde_json::to_value(prefix).expect("encode prefix");
    omitted
        .as_object_mut()
        .expect("object")
        .remove("hosted_tools");
    let decoded: AgentPromptPrewarmRequested =
        serde_json::from_value(omitted).expect("decode omitted hosted field");
    assert!(decoded.hosted_tools.is_empty());
    assert!(
        serde_json::to_value(decoded)
            .expect("encode empty")
            .get("hosted_tools")
            .is_none()
    );
}

/// Semantic size wrappers preserve scalar wire shape and existing arithmetic
/// overflow behavior without accepting cross-domain operands.
#[test]
fn token_and_byte_counts_preserve_scalar_shape_and_overflow_behavior() {
    assert_eq!(
        serde_json::to_value(TokenCount::ZERO).expect("serialize zero"),
        serde_json::json!(0)
    );
    assert_eq!(
        serde_json::from_value::<TokenCount>(serde_json::json!(u64::MAX))
            .expect("deserialize maximum"),
        TokenCount::MAX
    );
    assert_eq!(
        TokenCount::new(2).checked_add(TokenCount::new(3)),
        Some(TokenCount::new(5))
    );
    assert_eq!(TokenCount::MAX.checked_add(TokenCount::new(1)), None);
    assert_eq!(
        TokenCount::ZERO.saturating_sub(TokenCount::new(1)),
        TokenCount::ZERO
    );

    let mut encoded = Vec::new();
    ciborium::into_writer(&Some(ByteCount::MAX), &mut encoded).expect("serialize maximum");
    assert_eq!(
        ciborium::from_reader::<Option<u64>, _>(encoded.as_slice()).expect("decode scalar shape"),
        Some(u64::MAX)
    );
    assert_eq!(
        ByteCount::new(2).checked_add(ByteCount::new(3)),
        Some(ByteCount::new(5))
    );
    assert_eq!(ByteCount::ZERO.checked_sub(ByteCount::new(1)), None);
    assert_eq!(
        ByteCount::MAX.saturating_add(ByteCount::new(1)),
        ByteCount::MAX
    );
}

/// Standalone accounting keeps required session attribution and the closed
/// known-or-unknown usage tag stable across JSON and CBOR.
#[test]
fn standalone_execution_accounting_wire_requires_session_and_tags_usage() {
    let fact = crate::ProviderStandaloneExecutionAccounted {
        session_id: crate::SessionId::parse("session-accounting").expect("valid session"),
        agent_id: crate::AgentId::parse("agent-accounting").expect("valid agent"),
        agent_prompt_id: crate::AgentPromptId::parse("prompt-accounting").expect("valid prompt"),
        logical_attempt: crate::ProviderAttempt::ONE,
        transaction_id: crate::CompactionTransactionId::parse("transaction-accounting")
            .expect("valid transaction"),
        model: "provider/model".into(),
        backend: None,
        usage: crate::StandaloneExecutionUsage::Unknown,
        estimated_api_cost_rates: Some(crate::ESTIMATED_API_COST_FALLBACK),
        estimated_api_cost_increment: None,
        output: crate::StandaloneExecutionOutput::Rejected,
        finality: crate::StandaloneExecutionAccountingFinality::Final,
    };
    let mut json = serde_json::to_value(&fact).expect("serialize accounting JSON");
    assert_eq!(json["session_id"], "session-accounting");
    assert_eq!(json["usage"]["status"], "unknown");
    assert_eq!(json["finality"], "final");
    assert_eq!(
        serde_json::from_value::<crate::ProviderStandaloneExecutionAccounted>(json.clone())
            .expect("deserialize accounting JSON"),
        fact
    );
    json.as_object_mut()
        .expect("accounting object")
        .remove("session_id");
    assert!(
        serde_json::from_value::<crate::ProviderStandaloneExecutionAccounted>(json).is_err(),
        "session attribution is a required wire field"
    );

    let correction = crate::ProviderStandaloneExecutionAccountingCorrected {
        session_id: fact.session_id.clone(),
        agent_id: fact.agent_id.clone(),
        agent_prompt_id: fact.agent_prompt_id.clone(),
        logical_attempt: fact.logical_attempt,
        transaction_id: fact.transaction_id.clone(),
        model: fact.model.clone(),
        backend: None,
        usage: crate::StandaloneExecutionUsage::Unknown,
        estimated_api_cost_rates: fact.estimated_api_cost_rates,
        estimated_api_cost_increment: None,
        output: crate::StandaloneExecutionOutput::Rejected,
    };
    let json = serde_json::to_value(&correction).expect("serialize correction JSON");
    assert_eq!(json["usage"]["status"], "unknown");
    assert_eq!(
        serde_json::from_value::<crate::ProviderStandaloneExecutionAccountingCorrected>(json)
            .expect("deserialize correction JSON"),
        correction
    );
    let mut cbor = Vec::new();
    ciborium::into_writer(&fact, &mut cbor).expect("serialize accounting CBOR");
    assert_eq!(
        ciborium::from_reader::<crate::ProviderStandaloneExecutionAccounted, _>(cbor.as_slice())
            .expect("deserialize accounting CBOR"),
        fact
    );
}

/// Notice-purpose wire tags must remain explicit and independent of notice
/// level.
#[test]
fn harness_notice_purpose_serializes_all_closed_variants() {
    for (notice, expected) in [
        (
            HarnessNotice::response("test.response", "done", NoticeLevel::Info),
            "response",
        ),
        (
            HarnessNotice::alert("test.alert", "attention", NoticeLevel::Info),
            "alert",
        ),
        (
            HarnessNotice::diagnostic("test.diagnostic", "detail", NoticeLevel::Warning),
            "diagnostic",
        ),
    ] {
        let json = serde_json::to_value(notice).expect("serialize harness notice");
        assert_eq!(json["purpose"], expected);
    }
}

fn test_session_id(value: impl Into<String>) -> SessionId {
    SessionId::parse(value).expect("test session id")
}

fn test_agent_prompt_id(value: impl Into<String>) -> AgentPromptId {
    AgentPromptId::parse(value).expect("test agent prompt id")
}

/// Session and prompt identifiers accept only the approved bounded ASCII
/// grammar.
#[test]
fn session_scoped_identifiers_enforce_their_grammar() {
    let max = "a".repeat(SESSION_SCOPED_ID_MAX_LEN);
    assert_eq!(
        SessionId::parse("session_A-1")
            .expect("valid session id")
            .as_str(),
        "session_A-1"
    );
    assert_eq!(
        AgentPromptId::parse(max.clone())
            .expect("maximum-length prompt id")
            .as_str(),
        max
    );

    for invalid in ["", ".", "has/slash", "has space", "nul\0", "é"] {
        assert!(SessionId::parse(invalid).is_err(), "{invalid:?}");
        assert!(AgentPromptId::parse(invalid).is_err(), "{invalid:?}");
    }
    assert!(SessionId::parse("a".repeat(SESSION_SCOPED_ID_MAX_LEN + 1)).is_err());
    assert!(AgentPromptId::parse("a".repeat(SESSION_SCOPED_ID_MAX_LEN + 1)).is_err());
}

/// Serde decoding must reject invalid controlled identifiers so journals and
/// protocol messages fail closed instead of retaining unsafe historical values.
#[test]
fn session_scoped_identifier_deserialization_fails_closed() {
    for encoded in [r#""""#, r#""bad\u001bvalue""#, r#""bad.value""#] {
        assert!(serde_json::from_str::<SessionId>(encoded).is_err());
        assert!(serde_json::from_str::<AgentPromptId>(encoded).is_err());
    }

    let mut invalid_session = Vec::new();
    let mut invalid_prompt = Vec::new();
    ciborium::into_writer("bad.session", &mut invalid_session)
        .expect("encode invalid historical session id");
    ciborium::into_writer("bad prompt", &mut invalid_prompt)
        .expect("encode invalid historical prompt id");
    assert!(ciborium::from_reader::<SessionId, _>(invalid_session.as_slice()).is_err());
    assert!(ciborium::from_reader::<AgentPromptId, _>(invalid_prompt.as_slice()).is_err());
}

/// Every approved ASCII-ID family enforces its independent byte cap and the
/// complete shared lexical grammar at construction.
#[test]
fn controlled_identifier_families_enforce_all_boundaries() {
    macro_rules! assert_family {
        ($type:ty, $max:expr) => {{
            let allowed = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-";
            for character in allowed.chars() {
                assert!(<$type>::parse(character.to_string()).is_ok());
            }
            assert!(<$type>::parse("x".repeat($max)).is_ok());
            assert!(<$type>::parse("").is_err());
            assert!(<$type>::parse("x".repeat($max + 1)).is_err());

            for byte in 0_u8..=31 {
                assert!(<$type>::parse(format!("a{}b", char::from(byte))).is_err());
            }
            assert!(<$type>::parse(format!("a{}b", char::from(127))).is_err());
            for codepoint in 128_u32..=159 {
                let character = char::from_u32(codepoint).expect("C1 codepoint");
                assert!(<$type>::parse(format!("a{character}b")).is_err());
            }
            for invalid in ["é", "a/b", r"a\b", "a.b", "a b", "a:b", "a+b", "a=b", "a@b"] {
                assert!(<$type>::parse(invalid).is_err(), "{invalid:?}");
            }
        }};
    }

    assert_family!(AgentMessageId, 128);
    assert_family!(ActionInvocationId, 64);
    assert_family!(ShellCommandId, 64);
    assert_family!(AgentInitializationId, 64);
    assert_family!(AccountingRuntimeId, 32);
    assert_family!(AgentActivationCorrelationId, 128);
    assert_family!(ConnectionId, 128);
    assert_family!(ExtensionName, EXTENSION_NAME_MAX_BYTES);
    assert_family!(MessagePublisherId, 128);
}

/// Every approved ASCII-ID family keeps transparent JSON/CBOR output and
/// rejects malformed values through both deserializers.
#[test]
fn controlled_identifier_families_fail_closed_in_json_and_cbor() {
    macro_rules! assert_serde {
        ($type:ty, $valid:literal) => {{
            let identifier = <$type>::parse($valid).expect("valid controlled identifier");
            assert_eq!(
                serde_json::to_string(&identifier).expect("encode identifier as JSON"),
                concat!("\"", $valid, "\"")
            );
            assert_eq!(
                serde_json::from_str::<$type>(concat!("\"", $valid, "\""))
                    .expect("decode valid identifier from JSON"),
                identifier
            );

            let mut valid_cbor = Vec::new();
            ciborium::into_writer($valid, &mut valid_cbor)
                .expect("encode valid identifier as CBOR");
            assert_eq!(
                ciborium::from_reader::<$type, _>(valid_cbor.as_slice())
                    .expect("decode valid identifier from CBOR"),
                identifier
            );

            for invalid in ["", "bad.value", "bad/value", "bad value", "é"] {
                let json = serde_json::to_string(invalid).expect("encode invalid JSON string");
                assert!(serde_json::from_str::<$type>(&json).is_err());
                let mut cbor = Vec::new();
                ciborium::into_writer(invalid, &mut cbor)
                    .expect("encode invalid identifier as CBOR text");
                assert!(ciborium::from_reader::<$type, _>(cbor.as_slice()).is_err());
            }
        }};
    }

    assert_serde!(AgentMessageId, "message_1");
    assert_serde!(ActionInvocationId, "action_1");
    assert_serde!(ShellCommandId, "shell_1");
    assert_serde!(AgentInitializationId, "initialization_1");
    assert_serde!(AccountingRuntimeId, "runtime_1");
    assert_serde!(AgentActivationCorrelationId, "activation_1");
    assert_serde!(ConnectionId, "connection_1");
    assert_serde!(ExtensionName, "extension_1");
    assert_serde!(MessagePublisherId, "publisher_1");
}

/// Raw publisher claims remain unrestricted and lossless across both wire
/// codecs so report admission can audit or reject the exact peer value.
#[test]
fn raw_message_publisher_claim_round_trips_without_validation() {
    for claim in ["", "invalid publisher/☃", "control\u{1b}claim"] {
        let raw = RawMessagePublisherId::new(claim);
        let json = serde_json::to_string(&raw).expect("encode raw claim as JSON");
        assert_eq!(
            serde_json::from_str::<RawMessagePublisherId>(&json)
                .expect("decode raw claim from JSON")
                .as_str(),
            claim
        );
        let mut cbor = Vec::new();
        ciborium::into_writer(&raw, &mut cbor).expect("encode raw claim as CBOR");
        assert_eq!(
            ciborium::from_reader::<RawMessagePublisherId, _>(cbor.as_slice())
                .expect("decode raw claim from CBOR")
                .as_str(),
            claim
        );
    }
}

/// Outer-turn identity accepts only the exact derived `ot-{AgentPromptId}`
/// representation, including the prompt family's complete boundary behavior.
#[test]
fn outer_turn_identifier_enforces_exact_derived_grammar() {
    let max_prompt = "p".repeat(SESSION_SCOPED_ID_MAX_LEN);
    let maximum = format!("ot-{max_prompt}");
    assert_eq!(
        &*AgentOuterTurnId::parse(&maximum).expect("maximum derived outer-turn id"),
        maximum
    );
    for invalid in [
        "",
        "ot-",
        "turn-prompt",
        "ot-bad.prompt",
        "ot-bad/prompt",
        "ot-bad prompt",
        "ot-é",
    ] {
        assert!(AgentOuterTurnId::parse(invalid).is_err(), "{invalid:?}");
        let json = serde_json::to_string(invalid).expect("encode invalid outer-turn JSON");
        assert!(serde_json::from_str::<AgentOuterTurnId>(&json).is_err());
        let mut cbor = Vec::new();
        ciborium::into_writer(invalid, &mut cbor).expect("encode invalid outer-turn CBOR");
        assert!(ciborium::from_reader::<AgentOuterTurnId, _>(cbor.as_slice()).is_err());
    }
    assert!(
        AgentOuterTurnId::parse(format!("ot-{}", "p".repeat(SESSION_SCOPED_ID_MAX_LEN + 1)))
            .is_err()
    );
}

/// Invalid controlled identifiers fail at representative protocol and durable
/// event payload boundaries instead of entering routing or journal state.
#[test]
fn controlled_identifiers_fail_closed_at_protocol_and_journal_boundaries() {
    let invalid_hello = serde_json::json!({
        "protocol_version": PROTOCOL_VERSION,
        "client_name": "bad.extension",
        "client_kind": "tool",
        "capabilities": []
    });
    assert!(serde_json::from_value::<Hello>(invalid_hello.clone()).is_err());
    let mut hello_cbor = Vec::new();
    ciborium::into_writer(&invalid_hello, &mut hello_cbor)
        .expect("encode malformed protocol payload");
    assert!(ciborium::from_reader::<Hello, _>(hello_cbor.as_slice()).is_err());

    let invalid_message = serde_json::json!({
        "message_id": "bad.message",
        "sender_id": "agent-sender",
        "recipient": {"kind": "agent", "agent_id": "recipient-agent"},
        "message": "hello"
    });
    assert!(serde_json::from_value::<AgentMessageSent>(invalid_message.clone()).is_err());
    let mut message_cbor = Vec::new();
    ciborium::into_writer(&invalid_message, &mut message_cbor)
        .expect("encode malformed journal payload");
    assert!(ciborium::from_reader::<AgentMessageSent, _>(message_cbor.as_slice()).is_err());
}

/// Connection and extension identities cannot escape a path component because
/// their owning parsers reject separators, traversal punctuation, and controls.
#[test]
fn routing_identifier_path_components_are_safe_by_construction() {
    for invalid in [".", "..", "/", "\\", "a/b", r"a\b", "a\0b", "a\nb"] {
        assert!(ConnectionId::parse(invalid).is_err(), "{invalid:?}");
        assert!(ExtensionName::parse(invalid).is_err(), "{invalid:?}");
    }
}

/// The transient internal-prompt request must preserve absent/default
/// provenance and encode explicit timer provenance canonically.
#[test]
fn internal_prompt_activation_kind_is_optional_and_typed() {
    let base = ExtInternalPromptSubmitRequest {
        delivery_delay: None,
        agent_id: AgentId::parse("agent-timer").expect("agent id"),
        content: InternalPromptContent::Notice(ContextNotice::builder("wake")),
        ctx_id: None,
        activation_kind: None,
    };
    let absent = serde_json::to_value(&base).expect("serialize absent provenance");
    assert!(absent.get("activation_kind").is_none());
    assert_eq!(
        serde_json::from_value::<ExtInternalPromptSubmitRequest>(absent)
            .expect("decode absent provenance")
            .activation_kind,
        None
    );
    let timer = serde_json::to_value(ExtInternalPromptSubmitRequest {
        activation_kind: Some(InternalPromptActivationKind::Timer),
        ..base
    })
    .expect("serialize timer provenance");
    assert_eq!(timer["activation_kind"], "timer");
}

/// Locks the persisted adjacent-tag shape for both activation authorities so a
/// serde attribute change cannot silently make existing agent journals
/// unreadable.
#[test]
fn outer_turn_activation_shapes_round_trip_in_json_and_cbor() {
    let cases = [
        (
            AgentOuterTurnActivation::Journal {
                occurrence: AgentHead::Node(NodeId::new(7)),
            },
            serde_json::json!({
                "kind": "journal",
                "details": {
                    "occurrence": {
                        "kind": "node",
                        "node_id": 7
                    }
                }
            }),
        ),
        (
            AgentOuterTurnActivation::External {
                correlation_id: AgentActivationCorrelationId::parse("accepted-7")
                    .expect("test identifier must be valid"),
            },
            serde_json::json!({
                "kind": "external",
                "details": {
                    "correlation_id": "accepted-7"
                }
            }),
        ),
    ];
    for (activation, expected) in cases {
        let json = serde_json::to_value(&activation).expect("serialize activation JSON");
        assert_eq!(json, expected);
        assert_eq!(
            serde_json::from_value::<AgentOuterTurnActivation>(json)
                .expect("deserialize activation JSON"),
            activation
        );

        let mut encoded = Vec::new();
        ciborium::into_writer(&activation, &mut encoded).expect("serialize activation CBOR");
        let shape: CborValue =
            ciborium::from_reader(encoded.as_slice()).expect("decode activation CBOR shape");
        let CborValue::Map(fields) = shape else {
            panic!("activation CBOR must be a map");
        };
        let field = |name: &str| {
            fields.iter().find_map(|(key, value)| {
                (key == &CborValue::Text(name.to_owned())).then_some(value)
            })
        };
        assert_eq!(
            field("kind"),
            Some(&json_to_cbor(&expected["kind"])),
            "CBOR kind"
        );
        assert_eq!(
            field("details"),
            Some(&json_to_cbor(&expected["details"])),
            "CBOR details"
        );
        assert_eq!(
            ciborium::from_reader::<AgentOuterTurnActivation, _>(encoded.as_slice())
                .expect("deserialize activation CBOR"),
            activation
        );
    }
}

/// Locks the nested activation envelope inside its real event, preventing a
/// variant-only round trip from missing top-level event encoding regressions.
#[test]
fn outer_turn_started_event_preserves_nested_activation_shape() {
    let event = Event::AgentOuterTurnStarted(AgentOuterTurnStarted {
        agent_id: AgentId::parse("agent-7").expect("agent id"),
        session_id: test_session_id("session-7"),
        outer_turn_id: AgentOuterTurnId::for_prompt(&test_agent_prompt_id("ap-agent-7-0")),
        agent_prompt_id: test_agent_prompt_id("ap-agent-7-0"),
        runtime_id: AccountingRuntimeId::parse("runtime-7").expect("test identifier must be valid"),
        activation: AgentOuterTurnActivation::Journal {
            occurrence: AgentHead::Node(NodeId::new(7)),
        },
    });
    let json = serde_json::to_value(&event).expect("serialize event JSON");
    assert_eq!(json["event"], "agent.outer_turn_started");
    assert_eq!(json["payload"]["activation"]["kind"], "journal");
    assert_eq!(
        json["payload"]["activation"]["details"]["occurrence"],
        serde_json::json!({"kind": "node", "node_id": 7})
    );
    assert_eq!(
        serde_json::from_value::<Event>(json).expect("deserialize event JSON"),
        event
    );

    let mut encoded = Vec::new();
    ciborium::into_writer(&event, &mut encoded).expect("serialize event CBOR");
    assert_eq!(
        ciborium::from_reader::<Event, _>(encoded.as_slice()).expect("deserialize event CBOR"),
        event
    );
}

/// User-entered references may carry one convenience sigil, while canonical
/// parsing, storage, and serialization remain unsigiled and strict.
#[test]
fn agent_id_reference_parsing_normalizes_one_optional_at_prefix() {
    let bare = AgentId::parse_reference("worker-1").expect("bare reference");
    let prefixed = AgentId::parse_reference("@worker-1").expect("prefixed reference");

    assert_eq!(bare, prefixed);
    assert_eq!(prefixed.as_str(), "worker-1");
    assert_eq!(
        serde_json::to_string(&prefixed).expect("serialize agent id"),
        "\"worker-1\""
    );
    assert!(AgentId::parse("@worker-1").is_err());
    assert!(serde_json::from_str::<AgentId>("\"@worker-1\"").is_err());
}

/// Reference parsing must not turn empty, multiply sigiled, malformed, or
/// overlong user input into a valid durable identity.
#[test]
fn agent_id_reference_parsing_preserves_identifier_validation() {
    for invalid in ["", "@", "@@worker", "@bad/id", "@bad id"] {
        assert!(
            AgentId::parse_reference(invalid).is_err(),
            "{invalid:?} must be rejected"
        );
    }

    let longest = "a".repeat(AGENT_ID_MAX_LEN);
    assert!(AgentId::parse_reference(format!("@{longest}")).is_ok());
    assert!(AgentId::parse_reference(format!("@{longest}a")).is_err());
}

/// Metadata mutation ids enforce their byte bound at construction and serde
/// boundaries so a committed correlation cannot be silently rejected later.
#[test]
fn metadata_mutation_id_rejects_empty_and_oversized_values() {
    assert!(AgentMetadataMutationId::parse("").is_err());
    let oversized = "x".repeat(AGENT_METADATA_MUTATION_ID_MAX_BYTES + 1);
    assert!(AgentMetadataMutationId::parse(oversized.clone()).is_err());
    assert!(
        serde_json::from_value::<AgentMetadataMutationId>(serde_json::json!(oversized)).is_err()
    );
}

/// Metadata mutation requests have distinct transient wire names while their
/// canonical successor facts retain durable defaults.
#[test]
fn metadata_requests_have_distinct_transient_wire_names() {
    let agent_id = AgentId::parse("metadata-agent").expect("agent id");
    let set = AgentMetadataSet {
        agent_id: agent_id.clone(),
        key: AgentMetadataKey::new("ext_test_value"),
        value: CborValue::Text("value".to_owned()),
        mutation_id: None,
        inheritable: true,
    };
    let unset = AgentMetadataUnset {
        agent_id,
        key: AgentMetadataKey::new("ext_test_value"),
    };
    for (event, name) in [
        (
            Event::AgentMetadataSetRequest(set.clone()),
            EventName::AGENT_METADATA_SET_REQUEST,
        ),
        (
            Event::AgentMetadataUnsetRequest(unset.clone()),
            EventName::AGENT_METADATA_UNSET_REQUEST,
        ),
    ] {
        assert_eq!(event.name(), name);
        assert!(!event.defaults_to_persist());
        let encoded = serde_json::to_value(&event).expect("encode request");
        let expected_name = name.to_string();
        assert_eq!(
            encoded.get("event").and_then(serde_json::Value::as_str),
            Some(expected_name.as_str())
        );
        assert_eq!(
            serde_json::from_value::<Event>(encoded).expect("decode request"),
            event
        );
    }
    assert!(Event::AgentMetadataSet(set).defaults_to_persist());
    assert!(Event::AgentMetadataUnset(unset).defaults_to_persist());
}

/// Literal prompt provenance survives the UI wire boundary while legacy
/// requests without the marker retain ordinary command-processing behavior.
#[test]
fn ui_prompt_literal_marker_round_trips_and_defaults_false() {
    let request = UiPromptSubmitted {
        response_schema: None,
        delivery_delay: None,
        session_id: test_session_id("session"),
        text: ":skill example".to_owned(),
        literal: true,
        agent_id: AgentId::parse("worker").expect("agent id"),
        message_class: PromptMessageClass::User,
        originator: PromptOriginator::User,
        ctx_id: None,
    };
    let mut encoded = serde_json::to_value(&request).expect("encode literal prompt");
    assert_eq!(encoded.get("literal"), Some(&serde_json::Value::Bool(true)));
    assert_eq!(
        serde_json::from_value::<UiPromptSubmitted>(encoded.clone())
            .expect("decode literal prompt"),
        request
    );

    encoded
        .as_object_mut()
        .expect("prompt object")
        .remove("literal");
    let legacy =
        serde_json::from_value::<UiPromptSubmitted>(encoded).expect("decode legacy prompt");
    assert!(!legacy.literal);
}

/// Prefix syntax rejects ambiguous separators and non-provider-safe bytes.
#[test]
fn tool_prefix_validation_is_segmented_ascii() {
    for valid in ["a", "Work2", "team_ops"] {
        assert!(ToolNamePrefix::parse(valid).is_ok(), "{valid}");
    }
    for invalid in ["", "_a", "a_", "a__b", "a-b", "a b", "é"] {
        assert!(ToolNamePrefix::parse(invalid).is_err(), "{invalid}");
    }
}

/// Composition is exactly additive and envelope checks require a complete
/// underscore-delimited prefix component.
#[test]
fn tool_prefix_composition_is_additive_and_envelope_is_exact() {
    let prefix = ToolNamePrefix::parse("work").expect("prefix");
    assert_eq!(
        prefix
            .compose_tool_name(&ToolName::new("work_send"))
            .expect("compose")
            .as_str(),
        "work_work_send"
    );
    assert!(prefix.contains_tool_name(&ToolName::new("work_send")));
    assert!(!prefix.contains_tool_name(&ToolName::new("workspace_send")));
}

/// Ensures typed image output survives the durable CBOR protocol with exact
/// call provenance and bytes while its `Debug` representation stays
/// metadata-only.
#[test]
fn typed_image_tool_result_cbor_roundtrip_and_safe_debug() {
    let event = Event::ToolResult(ToolResult {
        captured_output: None,
        presentation: Default::default(),
        call_id: "call-image".into(),
        tool_name: ToolName::new("read_image"),
        tool_type: ToolType::Function,
        result: CborValue::Text("image/png image, 1x1".to_owned()),
        provider_content: vec![ToolResultContentPart::Image(ImageContent {
            media_type: ImageMediaType::Png,
            data: b"\x89PNG\r\n\x1a\nDATA".to_vec().into(),
            width: 1,
            height: 1,
            detail: ImageDetail::High,
        })],
        kind: ToolResultKind::Final,
        display: None,
        originator: PromptOriginator::User,
    });

    let mut encoded = Vec::new();
    ciborium::into_writer(&event, &mut encoded).expect("encode image event");
    let encoded_value: CborValue =
        ciborium::from_reader(encoded.as_slice()).expect("decode image event as generic CBOR");
    fn contains_bytes(value: &CborValue, expected: &[u8]) -> bool {
        match value {
            CborValue::Bytes(bytes) => bytes == expected,
            CborValue::Array(values) => values.iter().any(|value| contains_bytes(value, expected)),
            CborValue::Map(entries) => entries.iter().any(|(key, value)| {
                contains_bytes(key, expected) || contains_bytes(value, expected)
            }),
            CborValue::Tag(_, value) => contains_bytes(value, expected),
            _ => false,
        }
    }
    assert!(
        contains_bytes(&encoded_value, b"\x89PNG\r\n\x1a\nDATA"),
        "image data must use a CBOR byte string rather than an integer array"
    );
    let decoded: Event = ciborium::from_reader(encoded.as_slice()).expect("decode image event");
    assert_eq!(decoded, event);
    let debug = format!("{event:?}");
    assert!(debug.contains("<12 bytes>"));
    assert!(!debug.contains("[137, 80, 78, 71"));
}

/// Ensures prompt/event projections share canonical immutable image bytes
/// in-process instead of deep-copying a potentially multi-megabyte buffer.
#[test]
fn typed_image_clone_shares_immutable_bytes() {
    let image = ImageContent {
        media_type: ImageMediaType::Png,
        data: b"\x89PNG\r\n\x1a\nDATA".to_vec().into(),
        width: 1,
        height: 1,
        detail: ImageDetail::High,
    };
    let cloned = image.clone();

    assert!(std::sync::Arc::ptr_eq(&image.data, &cloned.data));
}

/// Manual retry controls and their correlated provider result must retain exact
/// prompt identity and typed scheduler status across the wire codec.
#[test]
fn retry_prompt_events_round_trip() {
    let request = Event::UiRetryPrompt(UiRetryPrompt {
        request_id: RetryPromptRequestId::parse("retry-1").expect("valid retry request id"),
        session_id: test_session_id("session-1"),
        target_agent_id: Some(AgentId::parse("agent-1").expect("valid agent id")),
        agent_prompt_id: Some(test_agent_prompt_id("prompt-1")),
    });
    let mut encoded = Vec::new();
    ciborium::into_writer(&request, &mut encoded).expect("encode retry request");
    assert_eq!(
        ciborium::from_reader::<Event, _>(encoded.as_slice()).expect("decode retry request"),
        request
    );

    let result = Event::ProviderRetryPromptResultReported(ProviderRetryPromptResult {
        request_id: RetryPromptRequestId::parse("retry-1").expect("valid retry request id"),
        agent_prompt_id: test_agent_prompt_id("prompt-1"),
        status: RetryPromptStatus::Accepted,
    });
    let mut encoded = Vec::new();
    ciborium::into_writer(&result, &mut encoded).expect("encode retry result");
    assert_eq!(
        ciborium::from_reader::<Event, _>(encoded.as_slice()).expect("decode retry result"),
        result
    );

    let ui_result = Event::UiRetryPromptResult(UiRetryPromptResult {
        request_id: RetryPromptRequestId::parse("retry-1").expect("valid retry request id"),
        target_agent_id: Some(AgentId::parse("agent-1").expect("valid agent id")),
        target_label: "worker".into(),
        status: Some(RetryPromptStatus::Accepted),
        message: "Retrying agent worker now.".into(),
    });
    assert_eq!(ui_result.name(), EventName::UI_RETRY_PROMPT_RESULT);
    let mut encoded = Vec::new();
    ciborium::into_writer(&ui_result, &mut encoded).expect("encode UI retry result");
    assert_eq!(
        ciborium::from_reader::<Event, _>(encoded.as_slice()).expect("decode UI retry result"),
        ui_result
    );
}

/// Locks each retry-control stage into its intended directional wrapper so a
/// future caller cannot accidentally send a provider result as a UI request or
/// bypass the harness-owned requester delivery.
#[test]
fn retry_prompt_events_use_emit_and_deliver_directional_wrappers() {
    let request = HarnessInputMessage::emit(Event::UiRetryPrompt(UiRetryPrompt {
        request_id: RetryPromptRequestId::parse("retry-direction").expect("valid retry request id"),
        session_id: test_session_id("session-1"),
        target_agent_id: Some(agent_id("agent-1")),
        agent_prompt_id: None,
    }));
    let provider_result = HarnessInputMessage::emit_transient(
        Event::ProviderRetryPromptResultReported(ProviderRetryPromptResult {
            request_id: RetryPromptRequestId::parse("retry-direction")
                .expect("valid retry request id"),
            agent_prompt_id: test_agent_prompt_id("prompt-1"),
            status: RetryPromptStatus::NotParked,
        }),
    );
    let ui_result =
        HarnessOutputMessage::deliver(Event::UiRetryPromptResult(UiRetryPromptResult {
            request_id: RetryPromptRequestId::parse("retry-direction")
                .expect("valid retry request id"),
            target_agent_id: Some(agent_id("agent-1")),
            target_label: "worker".into(),
            status: Some(RetryPromptStatus::NotParked),
            message: "No delayed provider retry is waiting for agent worker.".into(),
        }));

    for input in [request, provider_result] {
        let bytes = encode_harness_input_to_vec(&input).expect("encode retry input");
        assert_eq!(
            decode_harness_input_from_slice(&bytes).expect("decode retry input"),
            input
        );
        assert!(decode_harness_output_from_slice(&bytes).is_err());
    }
    let bytes = encode_harness_output_to_vec(&ui_result).expect("encode retry delivery");
    assert_eq!(
        decode_harness_output_from_slice(&bytes).expect("decode retry delivery"),
        ui_result
    );
    assert!(decode_harness_input_from_slice(&bytes).is_err());
}

/// Ensures manual-compaction request ids remain bounded and safe for notices,
/// persistence keys, and provider-independent correlation.
#[test]
fn compaction_request_id_validation() {
    assert!(CompactionRequestId::parse("cr-agent_1-42").is_ok());
    assert!(CompactionRequestId::parse("").is_err());
    assert!(CompactionRequestId::parse("cr/unsafe").is_err());
    assert!(CompactionRequestId::parse("x".repeat(MAX_COMPACTION_REQUEST_ID_LEN + 1)).is_err());
}

/// Ensures the two durable pre-start facts retain every immutable authority and
/// correlation field across the CBOR wire format.
#[test]
fn manual_compaction_request_events_round_trip() {
    let requested = Event::AgentManualCompactionRequested(AgentManualCompactionRequested {
        request_id: CompactionRequestId::parse("cr-wire").expect("request id"),
        target_agent_id: AgentId::parse("target").expect("target"),
        source: ManualCompactionSource::Tool(ManualToolCompactionSource {
            caller_agent_id: AgentId::parse("caller").expect("caller"),
            initiating_agent_prompt_id: test_agent_prompt_id("ap-origin"),
            initiating_tool_call_id: "call-origin".into(),
            initiating_tool_name: ManualCompactionTool::AgentCompact,
            visible_tool_name: ToolName::new("compact_other"),
            resume_inference: false,
        }),
        requested_target_head: AgentHead::Root,
        target_generation: crate::MaterializedPromptGeneration::from_inference_generation(7),
        model: "provider/model".into(),
    });
    let bytes = encode_message_to_vec(&requested).expect("encode request");
    assert_eq!(
        decode_message_from_slice::<Event>(&bytes).expect("decode request"),
        requested
    );

    let failed = Event::AgentManualCompactionRequestFailed(AgentManualCompactionRequestFailed {
        request_id: CompactionRequestId::parse("cr-wire").expect("request id"),
        target_agent_id: AgentId::parse("target").expect("target"),
        reason: ManualCompactionRequestFailureReason::RouteFailed,
    });
    let bytes = encode_message_to_vec(&failed).expect("encode failure");
    assert_eq!(
        decode_message_from_slice::<Event>(&bytes).expect("decode failure"),
        failed
    );
}

/// Plural wait durable DTOs preserve ordered distinct stable references and
/// reject records outside the approved one-through-64 bound.
#[test]
fn plural_wait_durable_dtos_are_ordered_and_bounded() {
    let call = |byte: u8| ToolCallRef {
        declaration: ObservationId::from_bytes([byte; 16]),
        item_index: u32::from(byte),
    };
    let mode = ToolWaitMode::ExactAll {
        targets: vec![call(1), call(2)],
    };
    let encoded = encode_message_to_vec(&mode).expect("encode plural wait mode");
    assert_eq!(
        decode_message_from_slice::<ToolWaitMode>(&encoded).expect("decode plural wait mode"),
        mode
    );
    let outcome = ToolWaitOutcome::CompletionsDelivered {
        sources: vec![
            WaitDeliveredSource {
                source_call: call(2),
                source_terminal: ObservationId::from_bytes([12; 16]),
                source_phase: ToolSourcePhase::Background,
                envelope: ToolOutputEnvelope::Identity,
            },
            WaitDeliveredSource {
                source_call: call(1),
                source_terminal: ObservationId::from_bytes([11; 16]),
                source_phase: ToolSourcePhase::Foreground,
                envelope: ToolOutputEnvelope::Identity,
            },
        ],
    };
    let encoded = encode_message_to_vec(&outcome).expect("encode plural wait outcome");
    assert_eq!(
        decode_message_from_slice::<ToolWaitOutcome>(&encoded).expect("decode plural wait outcome"),
        outcome
    );

    let empty = serde_json::json!({"exact_all":{"targets":[]}});
    assert!(serde_json::from_value::<ToolWaitMode>(empty).is_err());
    let over_limit = serde_json::json!({
        "exact_all": {
            "targets": (0..=MAX_WAIT_ALL_MEMBERS)
                .map(|index| call(u8::try_from(index).expect("bound fits u8")))
                .collect::<Vec<_>>()
        }
    });
    assert!(serde_json::from_value::<ToolWaitMode>(over_limit).is_err());
    let duplicate_targets = serde_json::json!({
        "exact_all": {"targets": [call(1), call(1)]}
    });
    assert!(serde_json::from_value::<ToolWaitMode>(duplicate_targets).is_err());
    let duplicate_sources = serde_json::json!({
        "kind": "completions_delivered",
        "sources": [
            {
                "source_call": call(1),
                "source_terminal": ObservationId::from_bytes([11; 16]),
                "source_phase": "background",
                "envelope": "identity"
            },
            {
                "source_call": call(1),
                "source_terminal": ObservationId::from_bytes([12; 16]),
                "source_phase": "foreground",
                "envelope": "identity"
            }
        ]
    });
    assert!(serde_json::from_value::<ToolWaitOutcome>(duplicate_sources).is_err());
}

fn agent_id(value: &str) -> AgentId {
    AgentId::parse(value).expect("test agent id")
}

/// Ensures `ui.prompt_draft` remains readable from older peers that emitted
/// only session/text liveness pings before drafts carried an explicit viewed
/// agent target.
#[test]
fn ui_prompt_draft_target_agent_id_defaults_to_none() {
    let value = serde_json::json!({
        "session_id": "s1",
        "text": "draft"
    });

    let draft: UiPromptDraft = serde_json::from_value(value).expect("legacy prompt draft");

    assert_eq!(draft.session_id, test_session_id("s1"));
    assert_eq!(draft.target_agent_id, None);
    assert_eq!(draft.text.as_deref(), Some("draft"));
}

/// Ensures content-free prompt-draft liveness events omit `text` rather than
/// serializing a JSON null while still accepting omitted content from peers.
#[test]
fn ui_prompt_draft_omits_absent_text_on_the_wire() {
    let draft = UiPromptDraft {
        session_id: test_session_id("s1"),
        target_agent_id: None,
        text: None,
    };

    let value = serde_json::to_value(&draft).expect("serialize content-free draft");

    assert_eq!(value, serde_json::json!({ "session_id": "s1" }));
    assert_eq!(
        serde_json::from_value::<UiPromptDraft>(value).expect("deserialize content-free draft"),
        draft
    );
}

fn user_text_item(text: &str) -> ContextItem {
    ContextItem::Message(MessageItem {
        provider_content: Vec::new(),
        role: ContextRole::User,
        content: vec![ContentPart::Text {
            text: text.to_owned(),
        }],
        phase: None,
        responses_raw_json: None,
    })
}

/// Ensures the optional Responses assistant-message replay sidecar is additive
/// for older persisted message items and round-trips when present.
#[test]
fn message_item_responses_raw_json_is_optional_and_round_trips() {
    let legacy = serde_json::json!({
        "role": "assistant",
        "content": [{ "type": "text", "text": "hello" }],
        "phase": "commentary"
    });
    let decoded: MessageItem = serde_json::from_value(legacy).expect("legacy message item");
    assert_eq!(decoded.responses_raw_json, None);

    let raw = r#"{"type":"message","id":"msg_raw","role":"assistant","content":[{"type":"output_text","text":"hello","annotations":[]}]}"#;
    let message = MessageItem {
        provider_content: Vec::new(),
        role: ContextRole::Assistant,
        content: vec![ContentPart::Text {
            text: "hello".to_owned(),
        }],
        phase: Some(MessagePhase::Commentary),
        responses_raw_json: Some(raw.to_owned()),
    };
    let encoded = serde_json::to_value(&message).expect("encode message");
    let decoded: MessageItem = serde_json::from_value(encoded).expect("round-trip message");

    assert_eq!(decoded.responses_raw_json.as_deref(), Some(raw));
}

/// Ensures the optional tool-call replay sidecars are additive for old
/// persisted context items while still round-tripping when a provider parser
/// records them for replay/cache identity.
#[test]
fn tool_call_item_replay_sidecars_are_optional_and_round_trip() {
    let raw_arguments = "{ \"z\" : 1, \"a\" : [2, 3] }";
    let call = ToolCallItem {
        call_id: "call-raw".into(),
        name: ToolName::new("shell"),
        tool_type: ToolType::Function,
        arguments: CborValue::Map(vec![
            (
                CborValue::Text("z".to_owned()),
                CborValue::Integer(1.into()),
            ),
            (
                CborValue::Text("a".to_owned()),
                CborValue::Array(vec![
                    CborValue::Integer(2.into()),
                    CborValue::Integer(3.into()),
                ]),
            ),
        ]),
        raw_arguments_json: Some(raw_arguments.to_owned()),
        responses_envelope: Some(ResponsesToolCallEnvelope {
            item_id: Some("fc_provider_item".to_owned()),
            status: Some("completed".to_owned()),
            extra_fields: Some(CborValue::Map(vec![(
                CborValue::Text("provider_future".to_owned()),
                CborValue::Text("kept".to_owned()),
            )])),
        }),
    };
    let mut legacy_value = serde_json::to_value(&call).expect("serialize legacy fixture");
    let legacy_object = legacy_value
        .as_object_mut()
        .expect("tool call serializes as object");
    legacy_object.remove("raw_arguments_json");
    legacy_object.remove("responses_envelope");
    let legacy_call: ToolCallItem =
        serde_json::from_value(legacy_value).expect("legacy tool call item");
    assert_eq!(legacy_call.raw_arguments_json, None);
    assert_eq!(legacy_call.responses_envelope, None);

    let round_trip: ToolCallItem =
        serde_json::from_value(serde_json::to_value(&call).expect("serialize tool call item"))
            .expect("deserialize tool call item");
    assert_eq!(
        round_trip.raw_arguments_json.as_deref(),
        Some(raw_arguments)
    );
    assert_eq!(round_trip.responses_envelope, call.responses_envelope);
}

/// Ensures opaque provider items require equivalent raw and structured forms.
#[test]
fn opaque_provider_item_raw_json_is_required_validated_and_round_trips() {
    let raw_json = r#"{"type":"compaction","z":1.2300,"a":1e+03}"#;
    let item = OpaqueProviderItem::from_raw_json(raw_json).expect("valid opaque item");

    let round_trip: OpaqueProviderItem =
        serde_json::from_value(serde_json::to_value(&item).expect("serialize opaque item"))
            .expect("deserialize opaque item");
    assert_eq!(round_trip.value(), item.value());
    assert_eq!(round_trip.raw_json(), raw_json);

    let serialized = serde_json::to_value(&item).expect("serialize opaque item");
    assert_eq!(serialized["tau_opaque_provider_item_version"], 0);
}

/// Opaque construction rejects malformed and contradictory raw JSON before an
/// invalid pair can enter runtime state.
#[test]
fn opaque_provider_item_construction_rejects_invalid_raw_json() {
    assert_eq!(
        OpaqueProviderItem::from_raw_json("{"),
        Err(OpaqueProviderItemError::MalformedRawJson)
    );
    assert_eq!(
        OpaqueProviderItem::try_new(CborValue::Null, r#"{"type":"reasoning"}"#),
        Err(OpaqueProviderItemError::SemanticMismatch)
    );
}

/// Semantic equality ignores JSON object member order at every nesting level
/// while retaining array order and scalar equality.
#[test]
fn opaque_provider_item_semantic_equality_ignores_nested_map_order() {
    let value = CborValue::Map(vec![
        (
            CborValue::Text("nested".to_owned()),
            CborValue::Array(vec![CborValue::Map(vec![
                (
                    CborValue::Text("second".to_owned()),
                    CborValue::Integer(2.into()),
                ),
                (
                    CborValue::Text("first".to_owned()),
                    CborValue::Integer(1.into()),
                ),
            ])]),
        ),
        (
            CborValue::Text("type".to_owned()),
            CborValue::Text("future".to_owned()),
        ),
    ]);

    assert!(
        OpaqueProviderItem::try_new(
            value,
            r#"{"type":"future","nested":[{"first":1,"second":2}]}"#
        )
        .is_ok()
    );

    for invalid in [
        CborValue::Map(vec![
            (
                CborValue::Text("type".to_owned()),
                CborValue::Text("future".to_owned()),
            ),
            (
                CborValue::Text("type".to_owned()),
                CborValue::Text("future".to_owned()),
            ),
        ]),
        CborValue::Map(vec![(
            CborValue::Integer(1.into()),
            CborValue::Text("future".to_owned()),
        )]),
    ] {
        assert_eq!(
            OpaqueProviderItem::try_new(invalid, r#"{"type":"future"}"#),
            Err(OpaqueProviderItemError::SemanticMismatch)
        );
    }
}

/// Durable decoding rejects old raw-less opaque records and outer/provider kind
/// disagreement instead of upgrading or accepting contradictory history.
#[test]
fn opaque_provider_item_decode_requires_raw_json_and_matching_outer_kind() {
    let missing_raw = serde_json::json!({
        "type": "reasoning",
        "payload": {
            "tau_opaque_provider_item_version": 0,
            "value": {"type": "reasoning"}
        }
    });
    assert!(serde_json::from_value::<ContextItem>(missing_raw).is_err());

    let mismatched_kind = ContextItem::Reasoning(
        OpaqueProviderItem::from_raw_json(r#"{"type":"compaction"}"#)
            .expect("valid canonical compaction payload"),
    );
    assert!(serde_json::to_value(mismatched_kind).is_err());

    let serialized_mismatch = serde_json::json!({
        "type": "reasoning",
        "payload": {
            "tau_opaque_provider_item_version": 0,
            "value": {"type": "compaction"},
            "raw_json": r#"{"type":"compaction"}"#
        }
    });
    assert!(serde_json::from_value::<ContextItem>(serialized_mismatch).is_err());

    for (label, value, raw_json) in [
        ("malformed raw", serde_json::Value::Null, "{"),
        (
            "contradictory representations",
            serde_json::Value::Null,
            r#"{"type":"reasoning"}"#,
        ),
    ] {
        let encoded = serde_json::json!({
            "type": "reasoning",
            "payload": {
                "tau_opaque_provider_item_version": 0,
                "value": value,
                "raw_json": raw_json
            }
        });
        assert!(
            serde_json::from_value::<ContextItem>(encoded).is_err(),
            "decoded {label}"
        );
    }

    for raw_json in ["null", r#"{"type":1}"#] {
        let item =
            OpaqueProviderItem::from_raw_json(raw_json).expect("semantically valid raw JSON");
        assert!(
            serde_json::to_value(ContextItem::UnknownProviderItem(item.clone())).is_err(),
            "unknown item accepted non-string type from {raw_json}"
        );
        let payload = serde_json::to_value(item).expect("serialize opaque payload");
        let encoded = serde_json::json!({
            "type": "unknown_provider_item",
            "payload": payload
        });
        assert!(
            serde_json::from_value::<ContextItem>(encoded).is_err(),
            "unknown item decoded non-string type from {raw_json}"
        );
    }
}

fn action_schema_fixture() -> ActionSchema {
    ActionSchema {
        version: tau_actions::ACTION_SCHEMA_VERSION,
        roots: vec![ActionCommand {
            name: ":email".to_owned(),
            description: "Review email approvals".to_owned(),
            action_id: None,
            args: Vec::new(),
            children: vec![ActionCommand {
                name: "out".to_owned(),
                description: "Outgoing approvals".to_owned(),
                action_id: None,
                args: Vec::new(),
                children: vec![ActionCommand {
                    name: "list".to_owned(),
                    description: "List queued outgoing email".to_owned(),
                    action_id: Some("email.out.list".to_owned()),
                    args: Vec::new(),
                    children: Vec::new(),
                }],
            }],
        }],
    }
}

fn representative_events() -> Vec<Event> {
    let mut events = vec![
        Event::ToolRegistrationDeclared(ToolRegistrationDeclared {
            tool: ToolSpec {
                exec_signature: None,
                cancellable: false,
                provider_scope: None,
                name: ToolName::new("echo"),
                model_visible_name: None,
                description: Some("Echo a payload".to_owned()),
                tool_type: ToolType::Function,
                parameters: None,
                format: None,
                tags: Vec::new(),
                enabled_by_default: true,
                background_support: None,
                examples: Vec::new(),
            },
            tool_group: None,
            prompt_fragment: None,
        }),
        Event::ToolRegister(ToolRegister {
            publisher_extension_id: crate::ExtensionName::parse("tool-extension")
                .expect("test extension name must satisfy the identifier grammar"),
            publisher_instance_id: ExtensionInstanceId::new(7),
            tool: echo_tool_spec(),
            tool_group: None,
            prompt_fragment: None,
        }),
        Event::ToolRequest(ToolRequest {
            call_id: "call-1".into(),
            tool_name: ToolName::new("echo"),
            tool_type: ToolType::Function,
            arguments: CborValue::Text("hello".to_owned()),
            agent_id: agent_id("agent-1"),
            originator: PromptOriginator::User,
        }),
        Event::ToolUnregistrationDeclared(ToolUnregistrationDeclared {
            tool_name: ToolName::new("old_echo"),
        }),
        Event::ToolUnregister(ToolUnregister {
            publisher_extension_id: crate::ExtensionName::parse("tool-extension")
                .expect("test extension name must satisfy the identifier grammar"),
            publisher_instance_id: ExtensionInstanceId::new(7),
            tool_name: ToolName::new("old_echo"),
        }),
        Event::ToolStarted(ToolStarted {
            model_visible_name: None,
            parent_call_id: None,
            invocation_policy: ToolInvocationPolicy::default(),
            call_id: "call-1".into(),
            tool_name: ToolName::new("echo"),
            arguments: CborValue::Text("hello".to_owned()),
            agent_id: agent_id("agent-1"),
            originator: PromptOriginator::User,
        }),
        Event::ToolRejected(ToolRejected {
            call_id: "call-rejected".into(),
            tool_name: ToolName::new("missing_tool"),
            tool_type: ToolType::Function,
            message: "no provider".to_owned(),
            originator: PromptOriginator::User,
        }),
        Event::ToolResultReported(ToolResult {
            captured_output: None,
            presentation: Default::default(),
            call_id: "call-1".into(),
            tool_name: ToolName::new("echo"),
            tool_type: ToolType::Function,
            result: CborValue::Text("reported hello".to_owned()),
            provider_content: Vec::new(),
            kind: ToolResultKind::Final,
            display: None,
            originator: PromptOriginator::User,
        }),
        Event::ToolResult(ToolResult {
            captured_output: None,
            presentation: Default::default(),
            call_id: "call-1".into(),
            tool_name: ToolName::new("echo"),
            tool_type: ToolType::Function,
            result: CborValue::Text("hello".to_owned()),
            provider_content: Vec::new(),
            kind: ToolResultKind::Final,
            display: None,
            originator: PromptOriginator::User,
        }),
        Event::ToolResultDisplay(ToolResultDisplay {
            call_id: "call-1".into(),
            tool_name: ToolName::new("echo"),
            tool_type: ToolType::Function,
            kind: ToolResultKind::Final,
            display: None,
            originator: PromptOriginator::User,
        }),
        Event::ToolErrorReported(ToolError {
            captured_output: None,
            presentation: Default::default(),
            call_id: "call-1".into(),
            tool_name: ToolName::new("missing_tool"),
            tool_type: ToolType::Function,
            message: "reported failure".to_owned(),
            details: None,
            display: None,
            originator: PromptOriginator::User,
        }),
        Event::ToolError(ToolError {
            captured_output: None,
            presentation: Default::default(),
            call_id: "call-1".into(),
            tool_name: ToolName::new("missing_tool"),
            tool_type: ToolType::Function,
            message: "no live provider".to_owned(),
            details: None,
            display: None,
            originator: PromptOriginator::User,
        }),
        Event::ToolBackgroundResult(ToolBackgroundResult {
            provider_content: Vec::new(),
            captured_output: None,
            call_id: "call-bg".into(),
            tool_name: ToolName::new("slow_echo"),
            tool_type: ToolType::Function,
            result: CborValue::Text("done".to_owned()),
            display: None,
            originator: PromptOriginator::User,
        }),
        Event::ToolBackgroundResultDisplay(ToolBackgroundResultDisplay {
            call_id: "call-bg".into(),
            tool_name: ToolName::new("slow_echo"),
            tool_type: ToolType::Function,
            display: None,
            originator: PromptOriginator::User,
        }),
        Event::ToolBackgroundError(ToolBackgroundError {
            restart_repair: false,
            outcome: Default::default(),
            captured_output: None,
            call_id: "call-bg-err".into(),
            tool_name: ToolName::new("slow_echo"),
            tool_type: ToolType::Function,
            message: "failed later".to_owned(),
            details: None,
            display: None,
            originator: PromptOriginator::User,
        }),
        Event::ToolProgressReported(ToolProgress {
            call_id: "call-1".into(),
            tool_name: ToolName::new("shell"),
            message: Some("provider running".to_owned()),
            progress: None,
            display: None,
        }),
        Event::ToolProgress(ToolProgress {
            call_id: "call-1".into(),
            tool_name: ToolName::new("shell"),
            message: Some("running".to_owned()),
            progress: Some(ProgressUpdate {
                current: Some(1),
                total: Some(10),
            }),
            display: None,
        }),
        Event::ToolCancelRequest(ToolCancelRequest {
            target_call_id: "call-1".into(),
        }),
        Event::ToolCancelledReported(ToolCancelled {
            output: None,
            captured_output: None,
            presentation: Default::default(),
            call_id: "call-1".into(),
            tool_name: ToolName::new("shell"),
            tool_type: ToolType::Function,
            display: None,
        }),
        Event::ToolCancelled(ToolCancelled {
            output: None,
            captured_output: None,
            presentation: Default::default(),
            call_id: "call-1".into(),
            tool_name: ToolName::new("shell"),
            tool_type: ToolType::Function,
            display: None,
        }),
        Event::ActionSchemaDeclared(ActionSchemaDeclared {
            schema: action_schema_fixture(),
        }),
        Event::ActionSchemaPublished(ActionSchemaPublished {
            extension_name: test_extension_name("std-email"),
            instance_id: 7.into(),
            schema: action_schema_fixture(),
        }),
        Event::ActionInvoke(ActionInvoke {
            invocation_id: ActionInvocationId::parse("act-1")
                .expect("test identifier must satisfy its grammar"),
            session_id: test_session_id("s1"),
            extension_name: test_extension_name("std-email"),
            instance_id: 7.into(),
            action_id: "email.out.list".to_owned(),
            raw_line: ":email out list".to_owned(),
            argv: Vec::new(),
            arguments: CborValue::Map(Vec::new()),
        }),
        Event::ActionResultReported(ActionResult {
            invocation_id: ActionInvocationId::parse("act-report-1")
                .expect("test identifier must satisfy its grammar"),
            action_id: "email.out.list".to_owned(),
            output: ActionOutput::Text {
                text: "reported output".to_owned(),
            },
        }),
        Event::ActionResult(ActionResult {
            invocation_id: ActionInvocationId::parse("act-1")
                .expect("test identifier must satisfy its grammar"),
            action_id: "email.out.list".to_owned(),
            output: ActionOutput::Text {
                text: "no queued mail".to_owned(),
            },
        }),
        Event::ActionErrorReported(ActionError {
            invocation_id: ActionInvocationId::parse("act-report-2")
                .expect("test identifier must satisfy its grammar"),
            action_id: "email.out.list".to_owned(),
            message: "reported failure".to_owned(),
            details: None,
        }),
        Event::ActionError(ActionError {
            invocation_id: ActionInvocationId::parse("act-2")
                .expect("test identifier must satisfy its grammar"),
            action_id: "email.out.list".to_owned(),
            message: "approval queue unavailable".to_owned(),
            details: None,
        }),
        Event::MessageDelivered(MessageDelivered {
            source_locator: None,
            read_only: false,
            message_options: Vec::new(),
            delivery_delay: None,
            attributes: Default::default(),
            connection_id: None,
            display_text: None,
            incoming_notice: None,
            native_binding: None,
            route_origin: None,
            idempotent_acceptance: false,
            links: None,
            reply_context: None,
            mention_evidence: None,
            presentation: None,
            publisher_extension_id: crate::MessagePublisherId::parse("bridge-main")
                .expect("canonical publisher id must satisfy the identifier grammar"),
            agent_id: MessageAgentTarget::new("agent"),
            message_id: MessageFactId::new("m1"),
            sender: MessageParty {
                stable_id: "u1".to_owned(),
                display_name: Some("Alice".to_owned()),
                sender_auth: Some(MessageSenderAuth::VerifiedAllowlisted),
                sender_trust: None,
            },
            conversation: Some(MessageConversation {
                stable_id: "c1".to_owned(),
                display_name: Some("General".to_owned()),
                alias: Some("general".to_owned()),
            }),
            text: "hello".to_owned(),
            extension_data: MessageExtensionData::default(),
        }),
        Event::MessageEdited(MessageEdited {
            delivery_delay: None,
            links: None,
            reply_context: None,
            mention_evidence: None,
            publisher_extension_id: crate::MessagePublisherId::parse("bridge-main")
                .expect("canonical publisher id must satisfy the identifier grammar"),
            agent_id: MessageAgentTarget::new("agent"),
            target: MessageFactRef {
                publisher_extension_id: RawMessagePublisherId::new("bridge-main"),
                message_id: MessageFactId::new("m1"),
            },
            actor: Some(MessageParty {
                stable_id: "u2".to_owned(),
                display_name: None,
                sender_auth: Some(MessageSenderAuth::VerifiedConversationAuthorized),
                sender_trust: None,
            }),
            conversation: None,
            text: "edited".to_owned(),
            previous_text: None,
            extension_data: MessageExtensionData::default(),
        }),
        Event::MessageDeleted(MessageDeleted {
            delivery_delay: None,
            publisher_extension_id: crate::MessagePublisherId::parse("bridge-main")
                .expect("canonical publisher id must satisfy the identifier grammar"),
            agent_id: MessageAgentTarget::new("agent"),
            target: MessageFactRef {
                publisher_extension_id: RawMessagePublisherId::new("other-bridge"),
                message_id: MessageFactId::new("future"),
            },
            actor: Some(MessageParty {
                stable_id: "u3".to_owned(),
                display_name: None,
                sender_auth: Some(MessageSenderAuth::TrustedMembership),
                sender_trust: None,
            }),
            conversation: None,
            extension_data: MessageExtensionData::default(),
        }),
        Event::MessageMoved(MessageMoved {
            delivery_delay: None,
            publisher_extension_id: crate::MessagePublisherId::parse("bridge-main")
                .expect("canonical publisher id must satisfy the identifier grammar"),
            agent_id: MessageAgentTarget::new("agent"),
            target: MessageFactRef {
                publisher_extension_id: RawMessagePublisherId::new("other-bridge"),
                message_id: MessageFactId::new("future"),
            },
            source: Some("old".to_owned()),
            destination: Some("new".to_owned()),
            extension_data: MessageExtensionData::default(),
        }),
        Event::MessageReactionAdded(MessageReactionAdded {
            delivery_delay: None,
            publisher_extension_id: crate::MessagePublisherId::parse("bridge-main")
                .expect("canonical publisher id must satisfy the identifier grammar"),
            agent_id: MessageAgentTarget::new("agent"),
            target: MessageFactRef {
                publisher_extension_id: RawMessagePublisherId::new("bridge-main"),
                message_id: MessageFactId::new("m1"),
            },
            actor: None,
            conversation: None,
            reaction: "👍".to_owned(),
            extension_data: MessageExtensionData::default(),
        }),
        Event::MessageReactionRemoved(MessageReactionRemoved {
            delivery_delay: None,
            publisher_extension_id: crate::MessagePublisherId::parse("bridge-main")
                .expect("canonical publisher id must satisfy the identifier grammar"),
            agent_id: MessageAgentTarget::new("agent"),
            target: MessageFactRef {
                publisher_extension_id: RawMessagePublisherId::new("bridge-main"),
                message_id: MessageFactId::new("m1"),
            },
            actor: None,
            conversation: None,
            reaction: "👍".to_owned(),
            extension_data: MessageExtensionData::default(),
        }),
        Event::MessageSent(MessageSent {
            links: None,
            publisher_extension_id: crate::MessagePublisherId::parse("bridge-main")
                .expect("canonical publisher id must satisfy the identifier grammar"),
            agent_id: MessageAgentTarget::new("agent"),
            message_id: MessageFactId::new("m2"),
            recipient: None,
            conversation: None,
            text: "reply".to_owned(),
            extension_data: MessageExtensionData::new(CborValue::Text("opaque".to_owned()))
                .expect("bounded extension data"),
        }),
        Event::UiPromptSubmitted(UiPromptSubmitted {
            response_schema: Some(Box::new(serde_json::json!({"type":"integer"}))),
            delivery_delay: None,
            literal: false,
            session_id: test_session_id("s1"),
            text: "hello".to_owned(),
            agent_id: agent_id("agent"),
            message_class: PromptMessageClass::User,
            originator: PromptOriginator::User,
            ctx_id: None,
        }),
        Event::AgentMessageSent(AgentMessageSent {
            peer_address: None,
            review_recipient: None,
            message_id: AgentMessageId::parse("msg-1")
                .expect("test identifier must satisfy its grammar"),
            sender_id: agent_id("engineer_abcd1234"),
            recipient: AgentMessageRecipient::Agent {
                agent_id: agent_id("recipient_agent"),
            },
            kind: AgentMessageKind::Message,
            sender_notice: None,
            message: "hello".to_owned().into(),
        }),
        Event::AgentMessageReceived(AgentMessageReceived {
            delivery_delay: None,
            peer_address: None,
            intended_recipient: None,
            route_request: None,
            peer_review: None,
            message_id: AgentMessageId::parse("msg-2")
                .expect("test identifier must satisfy its grammar"),
            sender_id: agent_id("engineer_abcd1234"),
            sender_session_id: None,
            cli_origin: None,
            recipient_id: agent_id("reviewer_efgh5678"),
            kind: AgentMessageKind::Message,
            watch_provider_status: None,
            watch_work_status: None,
            watch_long_wait: None,
            watch_lifecycle: None,
            sender_notice: None,
            recipient_notice: None,
            message: "hello back".to_owned().into(),
        }),
        Event::PeerMessageReviewUpdated(PeerMessageReviewUpdated {
            source: PeerMessageReviewReference {
                main_agent_id: agent_id("main"),
                durable_event_seq: 7,
            },
            action: PeerMessageReviewAction::Approve {
                allow: PeerMessageReviewAllow::Conversation,
                notice: Some("Communicate only about this task.".to_owned()),
            },
        }),
        Event::AgentAttentionRequested(AgentAttentionRequested {
            session_id: test_session_id("session_123"),
            agent_id: agent_id("engineer_child"),
            reason: "Approve the migration?".to_owned(),
        }),
        Event::AgentWatchesUpdated(AgentWatchesUpdated {
            session_id: test_session_id("session_123"),
            watcher_id: agent_id("engineer_parent"),
            watched_agent_ids: vec![agent_id("engineer_child")],
            changed_agent_id: Some(agent_id("engineer_child")),
            cause: AgentWatchUpdateCause::AgentWatchEnable,
        }),
        Event::AgentRuntimeUnavailable(AgentRuntimeUnavailable {
            session_id: test_session_id("session_123"),
            agent_id: agent_id("engineer_child"),
        }),
        Event::AgentStatsUpdated(AgentStatsUpdated {
            session_id: test_session_id("session_123"),
            agent_id: agent_id("engineer_child"),
            navigation_mode: AgentNavigationMode::Active,
            runtime_state: AgentRuntimeState::Running,
            turn_activity: AgentTurnActivity::Idle,
            tools: AgentToolStats {
                in_flight: 1,
                started_total: 1,
            },
            context: AgentContextStats::default(),
            inner_turns_total: None,
            queued_context_items: None,
            estimated_api_cost: Default::default(),
            creator_subtree_estimated_api_cost: Default::default(),
            work_status: Default::default(),
        }),
        Event::SessionStarted(SessionStarted {
            session_id: test_session_id("s1"),
            reason: SessionStartReason::Initial,
        }),
        Event::SessionChannelRouteChanged(Box::new(
            crate::channel_route::SessionChannelRouteChanged {
                session_id: test_session_id("s1"),
                instance: ExtensionName::parse("bridge").expect("instance"),
                scope: crate::channel_route::NativeScope::new(
                    vec!["tenant".into()],
                    vec!["channel".into()],
                    crate::channel_route::RouteLifetime::Stable,
                )
                .expect("scope"),
                locator: "bridge/infra".parse().expect("locator"),
                assignment: None,
            },
        )),
        Event::SessionPeerLaneChanged(Box::new(crate::peer_lane::SessionPeerLaneChanged::Assign(
            crate::peer_lane::PeerLane {
                session: test_session_id("s1"),
                peer: test_session_id("s2"),
                authority: crate::peer_lane::PeerLaneAuthority::Connected {
                    local_grant: ObservationId::from_bytes([1; 16]),
                    remote_grant: ObservationId::from_bytes([2; 16]),
                    source: crate::channel_route::RouteMember {
                        agent: agent_id("bob"),
                        creation: ObservationId::from_bytes([3; 16]),
                    },
                },
                assignment: crate::channel_route::RouteAssignment {
                    current: None,
                    request: None,
                    purpose: None,
                    issuer: crate::channel_route::RouteMember {
                        agent: agent_id("main"),
                        creation: ObservationId::from_bytes([4; 16]),
                    },
                    target: crate::channel_route::RouteMember {
                        agent: agent_id("alice"),
                        creation: ObservationId::from_bytes([5; 16]),
                    },
                    generation: ObservationId::from_bytes([6; 16]),
                },
            },
        ))),
        Event::SessionPeerConsentChanged(Box::new(
            crate::peer_consent::SessionPeerConsentChanged {
                offer: crate::peer_consent::PeerOffer {
                    owner: crate::peer_consent::PeerEndpoint {
                        session: test_session_id("s1"),
                        main: crate::channel_route::RouteMember {
                            agent: agent_id("main"),
                            creation: ObservationId::from_bytes([1; 16]),
                        },
                    },
                    peer: crate::peer_consent::PeerEndpoint {
                        session: test_session_id("s2"),
                        main: crate::channel_route::RouteMember {
                            agent: agent_id("other"),
                            creation: ObservationId::from_bytes([2; 16]),
                        },
                    },
                    generation: ObservationId::from_bytes([3; 16]),
                },
                decision: crate::peer_consent::PeerDecision::Offer,
            },
        )),
        Event::SessionAgentLoaded(SessionAgentLoaded {
            main: false,
            agent_initialization_id: AgentInitializationId::parse("test-init")
                .expect("test identifier must be valid"),

            session_id: test_session_id("s1"),
            agent_id: agent_id("engineer_abcd1234"),
            ephemeral: false,
        }),
        Event::SessionShutdown(SessionShutdown {
            session_id: test_session_id("s1"),
        }),
        Event::SessionAgentUnloaded(SessionAgentUnloaded {
            session_id: test_session_id("s1"),
            agent_id: agent_id("engineer_abcd1234"),
        }),
        Event::SessionReplayComplete(SessionReplayComplete {
            main_agent_id: None,
            session_id: test_session_id("s1"),
            error: None,
        }),
        Event::AgentPromptSubmitted(AgentPromptSubmitted {
            internal_content: None,
            delayed: false,
            inference_activation: false,
            agent_id: agent_id("engineer_abcd1234"),
            text: "hello".to_owned(),
            trusted_internal_spans: Vec::new(),
            message_class: PromptMessageClass::User,
            internal_kind: None,
            originator: PromptOriginator::User,
            submission_source: PromptSubmissionSource::HumanUi,
            display_name: None,
            ctx_id: None,
        }),
        Event::AgentPromptQueued(AgentPromptQueued {
            agent_id: agent_id("engineer_abcd1234"),
            text: "queued".to_owned(),
            message_class: PromptMessageClass::User,
            retain_on_user_cancel: false,
        }),
        Event::AgentPromptRecalled(AgentPromptRecalled {
            recall_intent: None,
            agent_id: agent_id("engineer_abcd1234"),
            text: "queued".to_owned(),
        }),
        Event::AgentPromptRejected(AgentPromptRejected {
            class_index: None,
            agent_id: agent_id("engineer_abcd1234"),
            message_class: PromptMessageClass::User,
            message: "no provider models".to_owned(),
        }),
        Event::AgentPromptSteered(AgentPromptSteered {
            internal_content: None,
            delayed: false,
            self_compaction_terminal: None,
            inference_activation: false,
            submission_source: PromptSubmissionSource::HarnessInternal,
            agent_id: agent_id("engineer_abcd1234"),
            text: "steer".to_owned(),
            trusted_internal_spans: Vec::new(),
            message_class: PromptMessageClass::User,
            internal_kind: None,
            ctx_id: None,
        }),
        Event::AgentCompactionTriggered(AgentCompactionTriggered {
            agent_id: agent_id("engineer_abcd1234"),
            originator: PromptOriginator::User,
            resume_inference: false,
        }),
        Event::AgentCompacted(AgentCompacted {
            effectiveness: None,
            compaction_input_bytes: None,
            original_input_tokens: None,
            compaction_output_tokens: None,
            compact_prompt_id: test_agent_prompt_id("ap-compacted"),
            model: ModelId::from("provider/model"),
            operation: PromptOperation::StandaloneCompaction,
            agent_id: agent_id("engineer_abcd1234"),
            transaction_id: CompactionTransactionId::parse("ct-compacted").expect("transaction id"),
            cut: AgentHead::Root,
            suffix_end: AgentHead::Root,
            replacement_window: vec![user_text_item("summary")],
        }),
        Event::AgentCompactionArchiveReady(AgentCompactionArchiveReady {
            agent_id: agent_id("engineer_abcd1234"),
            blob: CompactionRecallBlob {
                transaction_id: CompactionTransactionId::parse("ct-compacted")
                    .expect("transaction id"),
                key: "0123456789abcdef01234567".parse().expect("archive key"),
            },
        }),
        Event::AgentStandaloneCompactionStarted(AgentStandaloneCompactionStarted {
            compact_prompt_id: test_agent_prompt_id("ap-legacy-default"),
            operation: PromptOperation::StandaloneCompaction,
            agent_id: agent_id("engineer_abcd1234"),
            transaction_id: CompactionTransactionId::parse("ct-1").expect("transaction id"),
            cut: AgentHead::Root,
            resume_through: Some(AgentHead::Node(NodeId::new(1))),
            model: ModelId::from("provider/model"),
            originator: PromptOriginator::User,
            supersedes: None,
            trigger: StandaloneCompactionTrigger::Manual,
        }),
        Event::AgentStandaloneCompactionFailed(AgentStandaloneCompactionFailed {
            agent_id: agent_id("engineer_abcd1234"),
            transaction_id: CompactionTransactionId::parse("ct-1").expect("transaction id"),
            cut: AgentHead::Root,
            reason: StandaloneCompactionFailureReason::InvalidWindow,
            resume_through: Some(AgentHead::Node(NodeId::new(1))),
            context_retreat: None,
            output_length_continuation: None,
            error_category: None,
            incomplete_response: None,
        }),
        Event::AgentExecFinal(AgentExecFinal {
            agent_id: agent_id("engineer_abcd1234"),
            agent_prompt_id: test_agent_prompt_id("sp-1"),
            outer_turn_id: AgentOuterTurnId::for_prompt(&test_agent_prompt_id("sp-1")),
            call_id: "call-1".into(),
            through: AgentHead::Node(NodeId::new(7)),
            text: "Done".to_owned(),
        }),
        Event::AgentInferenceDispatchStarted(AgentInferenceDispatchStarted {
            agent_id: agent_id("engineer_abcd1234"),
            transaction_id: Some(CompactionTransactionId::parse("ct-1").expect("transaction id")),
            agent_prompt_id: test_agent_prompt_id("sp-1"),
            through: AgentHead::Node(NodeId::new(1)),
            model: ModelId::from("provider/model"),
            operation: PromptOperation::Inference,
            activation_cut: AgentHead::Root,
            output_length_continuation: None,
        }),
        Event::AgentPromptCreated(AgentPromptCreated {
            response_schema: Some(Box::new(serde_json::json!({"type":"object"}))),
            reusable_system_prompt_bytes: None,
            agent_prompt_id: test_agent_prompt_id("sp-1"),
            agent_id: agent_id("engineer_abcd1234"),
            session_id: test_session_id("session_123"),
            system_prompt: "You are helpful.".to_owned(),
            context: PromptContext {
                blocks: vec![ContextBlock::UserInput(UserInputBlock {
                    items: vec![user_text_item("hello")],
                })],
            },
            tools: vec![ToolDefinition {
                name: ToolName::new("read"),
                model_visible_name: None,
                description: Some("Read a file".to_owned()),
                tool_type: ToolType::Function,
                parameters: None,
                format: None,
            }],
            tools_ref: None,
            local_summary_continuation: Vec::new(),
            summary_time: None,
            hosted_tools: Vec::new(),
            model: "test/model".parse().expect("model id"),
            model_params: ModelParams::default(),
            tool_choice: ToolChoice::default(),
            originator: PromptOriginator::User,
            ctx_id: None,
            compaction: None,
            operation: PromptOperation::Inference,
        }),
        Event::AgentPromptStarted(AgentPromptStarted {
            compaction_recall_blob: None,
            model_params: Some(ModelParams::default()),
            outer_turn_id: None,

            agent_prompt_id: test_agent_prompt_id("sp-1"),
            agent_id: agent_id("engineer_abcd1234"),
            session_id: test_session_id("session_123"),
            model: "test/model".parse().expect("model id"),
            operation: PromptOperation::Inference,
            originator: PromptOriginator::User,
            ctx_id: None,
        }),
        Event::AgentPromptTerminated(AgentPromptTerminated {
            automatic_compaction_decision: None,
            agent_id: agent_id("engineer_abcd1234"),
            agent_prompt_id: test_agent_prompt_id("sp-stale"),
            reason: AgentPromptTerminationReason::Stale,
            originator: PromptOriginator::User,
        }),
        Event::AgentPromptPrewarmRequested(AgentPromptPrewarmRequested {
            agent_id: agent_id("engineer_abcd1234"),
            session_id: test_session_id("s1"),
            system_prompt: "You are helpful.".to_owned(),
            context: PromptContext { blocks: Vec::new() },
            tools: Vec::new(),
            model: Some("openai/gpt-4.1".parse().expect("model id")),
            hosted_tools: Vec::new(),
            model_params: ModelParams::default(),
            tool_choice: ToolChoice::Auto,
            originator: PromptOriginator::User,
        }),
        Event::AgentUserMessageInjected(AgentUserMessageInjected {
            discovery_context: None,
            inference_activation: false,
            agent_id: agent_id("engineer_abcd1234"),
            text: "injected".to_owned(),
            message_class: PromptMessageClass::Internal,
        }),
        Event::AgentHeadMoved(AgentHeadMoved {
            agent_id: agent_id("engineer_abcd1234"),
            head: AgentHead::Root,
        }),
        Event::AgentStarted(AgentStarted {
            creator: Some(AgentCreator::default()),

            agent_id: agent_id("engineer_abcd1234"),
            parent_agent: None,
            role: "engineer".to_owned(),
            display_name: Some("Main".to_owned()),
            metadata: Vec::new(),
            ephemeral: false,
        }),
        Event::AgentDisplayNameSet(AgentDisplayNameSet {
            agent_id: agent_id("engineer_abcd1234"),
            display_name: "Main".to_owned(),
        }),
        Event::AgentMetadataSet(AgentMetadataSet {
            agent_id: agent_id("engineer_abcd1234"),
            key: "cwd".into(),
            value: CborValue::Text("/tmp".to_owned()),
            inheritable: true,
            mutation_id: None,
        }),
        Event::AgentMetadataUnset(AgentMetadataUnset {
            agent_id: agent_id("engineer_abcd1234"),
            key: "cwd".into(),
        }),
        Event::AgentMetadataSetRequest(AgentMetadataSet {
            agent_id: agent_id("engineer_abcd1234"),
            key: "cwd".into(),
            value: CborValue::Text("/tmp".to_owned()),
            inheritable: true,
            mutation_id: None,
        }),
        Event::AgentMetadataUnsetRequest(AgentMetadataUnset {
            agent_id: agent_id("engineer_abcd1234"),
            key: "cwd".into(),
        }),
        Event::AgentReplayComplete(AgentReplayComplete {
            timer_presets_pending: false,
            agent_id: agent_id("engineer_abcd1234"),
            session_id: Some(test_session_id("s1")),
            error: None,
        }),
        Event::ProviderPromptSubmitted(ProviderPromptSubmitted {
            agent_prompt_id: test_agent_prompt_id("sp-1"),
            originator: PromptOriginator::User,
        }),
        Event::ProviderResponseUpdated(ProviderResponseUpdated {
            agent_prompt_id: test_agent_prompt_id("sp-1"),
            agent_id: agent_id("engineer_abcd1234"),
            deltas: vec![ProviderResponseTextDelta::Message {
                output_index: 0,
                text: "Hi".to_owned(),
                phase: None,
            }],
            compaction: None,
            status: None,
            response_stats: None,
            originator: PromptOriginator::User,
        }),
        Event::ProviderResponseFinished(ProviderResponseFinished {
            dispatch_to_first_semantic_us: None,
            compaction_input_bytes: None,
            error_category: None,
            automatic_compaction_decision: None,
            estimated_api_cost_rates: None,
            estimated_api_cost_increment: None,

            agent_prompt_id: test_agent_prompt_id("sp-1"),
            agent_id: agent_id("engineer_abcd1234"),
            output_items: vec![ContextItem::Message(MessageItem {
                provider_content: Vec::new(),
                role: ContextRole::Assistant,
                content: vec![ContentPart::Text {
                    text: "Hi there".to_owned(),
                }],
                phase: None,
                responses_raw_json: None,
            })],
            stop_reason: ProviderStopReason::EndTurn,
            error: None,
            failure_kind: None,
            context_limit_telemetry: None,
            interrupted_retry: false,
            accepted_trailer_text: Vec::new(),
            full_tool_call_displays: Vec::new(),
            streamed_tool_items: Vec::new(),
            final_status_disposition: FinalStatusDisposition::Accepted,
            recovery_disposition: ContextRecoveryDisposition::None,
            output_length_disposition: OutputLengthDisposition::None,
            usage: None,
            originator: PromptOriginator::User,

            compaction_original_input_tokens: None,
            compaction_output_tokens: None,
            backend: None,
            provider_attempt: Default::default(),
            provider_response_id: None,
            ws_pool_delta: None,
        }),
        Event::ProviderCacheMissDiagnostic(ProviderCacheMissDiagnostic {
            agent_prompt_id: test_agent_prompt_id("sp-1"),
            model: "openai/gpt-4.1".parse().expect("model id"),
            originator: PromptOriginator::User,
            tool_choice: ToolChoice::Auto,
            ws_pool_delta: None,
            input_tokens: 1000,
            cached_tokens: 100,
            previous_input_tokens: 900,
            cacheable_input_tokens: 800,
            corrected_cache_efficiency: 0.125,
        }),
        Event::ExtensionStarting(ExtensionStarting {
            instance_id: 1.into(),
            extension_name: test_extension_name("shell"),
            pid: Some(1234),
        }),
        Event::ExtensionReady(ExtensionReady {
            instance_id: 1.into(),
            extension_name: test_extension_name("shell"),
            pid: Some(1234),
        }),
        Event::ExtensionExited(ExtensionExited {
            instance_id: 1.into(),
            extension_name: test_extension_name("shell"),
            pid: Some(1234),
            exit_code: Some(0),
            signal: None,
        }),
        Event::ExtensionRestarting(ExtensionRestarting {
            instance_id: 1.into(),
            extension_name: test_extension_name("shell"),
            pid: Some(1234),
            attempt: 2,
            reason: Some("hot reload".to_owned()),
        }),
        Event::ExtensionSessionDiscoverySnapshotDeclared(
            ExtensionSessionDiscoverySnapshotDeclared {
                catalog: None,
                frontmatter_diagnostics: Vec::new(),
                session_id: test_session_id("s1"),
                skills: vec![DiscoverySkillCandidate {
                    scope: DiscoveryScope::Other,
                    visibility: Default::default(),
                    name: "brave-search".into(),
                    description: "Web search via Brave API".to_owned(),
                    file_path: "/home/user/.agents/skills/brave-search/SKILL.md".into(),
                    add_to_prompt: true,
                    user_invocable: true,
                    disable_model_invocation: false,
                    argument_hint: Some("<query>".to_owned()),
                    sampled_modified: Some(DiscoveryModifiedMicros::new(123_000_000)),
                }],
                agents_files: vec![DiscoveryAgentsFile {
                    scope: DiscoveryScope::Other,
                    display_path: None,
                    file_path: "/home/user/src/project/AGENTS.md".into(),
                    content: "# Project instructions\n- Run tests".to_owned(),
                }],
            },
        ),
        Event::ExtensionAgentDiscoverySnapshotDeclared(ExtensionAgentDiscoverySnapshotDeclared {
            catalog: None,
            workdir_binding: None,
            refresh_id: None,
            discovery_error: None,
            frontmatter_diagnostics: Vec::new(),
            session_id: test_session_id("s1"),
            agent_id: agent_id("agent-1"),
            agent_initialization_id: AgentInitializationId::parse("init-1")
                .expect("test identifier must be valid"),
            skills: vec![DiscoverySkillCandidate {
                scope: DiscoveryScope::Other,
                visibility: Default::default(),
                name: "local-search".into(),
                description: "Search locally".to_owned(),
                file_path: "/project/.agents/skills/local-search/SKILL.md".into(),
                add_to_prompt: false,
                user_invocable: true,
                disable_model_invocation: true,
                argument_hint: None,
                sampled_modified: Some(DiscoveryModifiedMicros::new(-1)),
            }],
            agents_files: vec![DiscoveryAgentsFile {
                scope: DiscoveryScope::Other,
                display_path: None,
                file_path: "/project/AGENTS.md".into(),
                content: "Run local checks.".to_owned(),
            }],
        }),
        Event::ExtensionContextProviderRegister(ExtensionContextProviderRegister {}),
        Event::ExtensionSessionContextProviderRegister(ExtensionSessionContextProviderRegister {}),
        Event::ExtensionContextReady(ExtensionContextReady {
            agent_initialization_id: AgentInitializationId::parse("test-init")
                .expect("test identifier must be valid"),

            session_id: test_session_id("s1"),
            agent_id: agent_id("agent-1"),
        }),
        Event::ExtensionSessionContextReady(ExtensionSessionContextReady {
            session_id: test_session_id("s1"),
        }),
        Event::ExtAgentContextPublish(ExtAgentContextPublish {
            session_id: test_session_id("test-session"),
            agent_initialization_id: AgentInitializationId::parse("test-init")
                .expect("test identifier must be valid"),

            agent_id: agent_id("agent-1"),
            key: "cwd".into(),
            value: AgentContextValue(serde_json::json!("/tmp/project")),
        }),
        Event::ExtPromptFragmentPublish(ExtPromptFragmentPublish {
            fragment: PromptFragment::new(
                "style-guide",
                PromptPriority::new(100),
                PromptContent::new("Be concise."),
            ),
        }),
        Event::ExtInternalPromptSubmitRequest(ExtInternalPromptSubmitRequest {
            delivery_delay: None,
            agent_id: agent_id("agent-1"),
            content: InternalPromptContent::Data("internal extension prompt".into()),
            ctx_id: Some("ctx-1".to_owned()),
            activation_kind: None,
        }),
        Event::StartAgentRequest(StartAgentRequest {
            trusted_internal_spans: Vec::new(),
            query_id: "query-1".to_owned(),
            instruction: "check this".to_owned(),
            role: Some("reviewer".to_owned()),
            input_stats: ToolUseStats::default(),
            tool_call_id: Some("delegate-call".into()),
            task_name: Some("review".to_owned()),
            parent_agent: Some(agent_id("agent-1")),
        }),
        Event::StartAgentAccepted(StartAgentAccepted {
            start_id: StartOperationId(1),
            query_id: "query-1".to_owned(),
            agent_id: agent_id("delegate_1"),
        }),
        Event::AgentStartFailed(AgentStartFailed {
            start_id: StartOperationId(1),
            agent_id: agent_id("delegate_1"),
            phase: AgentStartPhase::AgentPromptSubmitted,
            reason: AgentStartFailure::InterceptionDropped,
        }),
        Event::StartAgentResult(StartAgentResult {
            query_id: "query-1".to_owned(),
            text: "looks good".to_owned(),
            error: None,
        }),
        Event::AgentTimerPresetsAbandoned(crate::timer_preset::AgentTimerPresetsAbandoned {
            session_id: test_session_id("s1"),
            agent_id: agent_id("agent-1"),
        }),
        Event::AgentTimerPresetsApplied(crate::timer_preset::AgentTimerPresetsApplied {
            session_id: test_session_id("s1"),
            agent_id: agent_id("agent-1"),
            started_at: UnixMicros::new(1),
            previous_end: None,
            timers: Default::default(),
        }),
        Event::AgentInitializationContextSet(AgentInitializationContextSet {
            discovery_items: Vec::new(),
            discovery_revision: 0,
            discovery_refreshes: Vec::new(),
            discovery_diagnostics: Vec::new(),
            session_id: test_session_id("s1"),
            agent_id: agent_id("agent-1"),
            agent_initialization_id: AgentInitializationId::parse("init-1")
                .expect("test identifier must be valid"),
            agents_message: Some("project instructions".to_owned()),
            effective_skills: vec![
                DiscoveryEffectiveSkill {
                    visibility: Default::default(),
                    name: "brave-search".into(),
                    description: "Web search via Brave API".to_owned(),
                    source: DiscoveryEffectiveSkillSource::File {
                        owner: None,
                        scope: DiscoveryScope::Other,
                        path: "/home/user/.agents/skills/brave-search/SKILL.md".into(),
                    },
                    add_to_prompt: true,
                    user_invocable: true,
                    disable_model_invocation: false,
                    argument_hint: Some("<query>".to_owned()),
                },
                DiscoveryEffectiveSkill {
                    visibility: Default::default(),
                    name: "tau-self-knowledge".into(),
                    description: "Explain Tau".to_owned(),
                    source: DiscoveryEffectiveSkillSource::BuiltIn,
                    add_to_prompt: true,
                    user_invocable: true,
                    disable_model_invocation: false,
                    argument_hint: None,
                },
            ],
            agents_files: vec![DiscoveryAgentsFileSummary {
                display_path: None,
                file_path: "/home/user/src/project/AGENTS.md".into(),
                lines: 2,
                bytes: 32,
            }],
        }),
        Event::ExtensionEvent(
            CustomEvent::try_new(
                "demo.progress".parse().expect("event name"),
                Some(test_session_id("s1")),
                CborValue::Text("working".to_owned()),
            )
            .expect("valid custom event"),
        ),
        Event::ProviderModelsDeclared(ProviderModelsDeclared { models: Vec::new() }),
        Event::ProviderModelsUpdated(ProviderModelsUpdated {
            publisher_extension_id: crate::ExtensionName::parse("provider")
                .expect("test extension name must satisfy the identifier grammar"),
            models: vec![ProviderModelInfo {
                id: "openai/gpt-4.1".parse().expect("model id"),
                display_name: Some("GPT-4.1".to_owned()),
                tags: Vec::new(),
                hosted_tool_capabilities: Vec::new(),
                supported_tool_types: vec![],
                input_modalities: Vec::new(),
                tool_result_modalities: Vec::new(),
                supports_parallel_tool_calls: true,
                default_affinity: 0,
                context_window: TokenCount::new(128_000),
                max_input_tokens: None,
                max_output_tokens: None,
                efforts: crate::ReasoningEffortCapability::mapped(vec![
                    NativeReasoningEffort::None,
                    NativeReasoningEffort::Low,
                    NativeReasoningEffort::Medium,
                    NativeReasoningEffort::High,
                ]),
                verbosities: vec![Verbosity::Low, Verbosity::Medium, Verbosity::High],
                thinking_summaries: vec![ThinkingSummary::Off],
                supports_compaction: false,
                supports_standalone_compaction: false,
                standalone_compaction_generation_negative: false,
                standalone_compaction_threshold: None,
                cache_policy: None,
                est_uncached_input_cost_1m_usd: Default::default(),
                est_cached_input_cost_1m_usd: Default::default(),
                est_cache_write_input_cost_1m_usd: Default::default(),
                est_output_cost_1m_usd: Default::default(),
                est_cache_storage_cost_1m_token_hour_usd: Default::default(),
            }],
        }),
        Event::ProviderModelDeclarationDiagnostic(ProviderModelDeclarationDiagnostic {
            publisher_extension_id: crate::ExtensionName::parse("provider")
                .expect("test extension name must satisfy the identifier grammar"),
            model: "openai/invalid".parse().expect("model id"),
            issues: vec![
                ProviderModelDeclarationIssue::ContextWindowZero,
                ProviderModelDeclarationIssue::StandaloneCompactionPrefixBudgetZero,
            ],
        }),
        Event::HarnessAgentDiscoveryRefreshRequested(HarnessAgentDiscoveryRefreshRequested {
            full_refresh: false,
            session_id: test_session_id("s1"),
            agent_id: agent_id("agent-1"),
            agent_initialization_id: AgentInitializationId::parse("init-1").expect("load"),
            metadata_key: AgentMetadataKey::new("ext_core-shell_cwd"),
            metadata_value: Some(CborValue::Text("/project".to_owned())),
            refresh_id: 1,
            retained_user_state: vec![1, 2, 3],
        }),
        Event::HarnessAgentContextInitialized(HarnessAgentContextInitialized {
            discovery_revision: 0,
            discovery_refreshes: Vec::new(),
            discovery_diagnostics: Vec::new(),
            effective_skills: Vec::new(),
            session_id: test_session_id("s1"),
            agent_id: agent_id("agent-1"),
            agent_initialization_id: AgentInitializationId::parse("init-1")
                .expect("test identifier must be valid"),
            listed_skills: vec![DiscoveryEffectiveSkill {
                visibility: Default::default(),
                name: "tau-self-knowledge".into(),
                description: "Explain Tau".to_owned(),
                source: DiscoveryEffectiveSkillSource::BuiltIn,
                add_to_prompt: true,
                user_invocable: true,
                disable_model_invocation: false,
                argument_hint: None,
            }],
            agents_files: vec![DiscoveryAgentsFileSummary {
                display_path: None,
                file_path: "/project/AGENTS.md".into(),
                lines: 1,
                bytes: 17,
            }],
        }),
        Event::HarnessSessionSkillsAvailable(HarnessSessionSkillsAvailable {
            session_id: test_session_id("s1"),
            skills: vec![DiscoveryEffectiveSkill {
                visibility: Default::default(),
                name: "brave-search".into(),
                description: "Web search via Brave API".to_owned(),
                source: DiscoveryEffectiveSkillSource::File {
                    owner: None,
                    scope: DiscoveryScope::Other,
                    path: "/home/user/.agents/skills/brave-search/SKILL.md".into(),
                },
                add_to_prompt: true,
                user_invocable: true,
                disable_model_invocation: false,
                argument_hint: Some("<query>".to_owned()),
            }],
        }),
        Event::ProviderQuotaReplaceReported(ProviderQuotaReplace {
            provider: ProviderName::new("chatgpt"),
            profile_epoch: ProviderQuotaEpoch::parse("epoch-1").expect("epoch"),
            sequence: ProviderQuotaSequence::new(1),
            establishes_new_epoch: true,
            windows: Vec::new(),
            route_bindings: Vec::new(),
        }),
        Event::ProviderQuotaPatchReported(ProviderQuotaPatch {
            provider: ProviderName::new("chatgpt"),
            profile_epoch: ProviderQuotaEpoch::parse("epoch-1").expect("epoch"),
            sequence: ProviderQuotaSequence::new(2),
            windows: Vec::new(),
            removed_window_keys: Vec::new(),
            route_bindings: Vec::new(),
        }),
        Event::ProviderQuotaClearReported(ProviderQuotaClear {
            provider: ProviderName::new("chatgpt"),
            profile_epoch: ProviderQuotaEpoch::parse("epoch-1").expect("epoch"),
            sequence: ProviderQuotaSequence::new(3),
        }),
        Event::ProviderToolResult(ToolResult {
            captured_output: None,
            presentation: Default::default(),
            call_id: "call-1".into(),
            tool_name: ToolName::new("echo"),
            tool_type: ToolType::Function,
            result: CborValue::Text("provider-visible completion".to_owned()),
            provider_content: Vec::new(),
            kind: ToolResultKind::BackgroundPlaceholder,
            display: None,
            originator: PromptOriginator::User,
        }),
        Event::ProviderToolError(ToolError {
            captured_output: None,
            presentation: Default::default(),
            call_id: "call-1".into(),
            tool_name: ToolName::new("missing_tool"),
            tool_type: ToolType::Function,
            message: "provider-visible failure".to_owned(),
            details: None,
            display: None,
            originator: PromptOriginator::User,
        }),
        Event::HarnessNotice(HarnessNotice::diagnostic(
            notice_kind::HARNESS_NOTICE,
            "ready",
            NoticeLevel::Info,
        )),
        Event::HarnessSessionDir(HarnessSessionDir {
            session_id: test_session_id("s1"),
            path: "/tmp/tau/session".into(),
            status: SessionDirStatus::New,
        }),
        Event::HarnessUiDir(HarnessUiDir {
            path: "/tmp/tau/ui".into(),
        }),
        Event::HarnessModelsAvailable(HarnessModelsAvailable {
            models: vec!["openai/gpt-4.1".parse().expect("model id")],
        }),
        Event::HarnessRolesAvailable(HarnessRolesAvailable {
            roles: vec![HarnessRoleInfo {
                name: "engineer".to_owned(),
                description: "Engineer".to_owned(),
                role_description: Some("Writes code".to_owned()),
                details: Some(HarnessRoleDetails {
                    inference_compaction: None,
                    compactions: Vec::new(),
                    model: Some("openai/gpt-4.1".parse().expect("model id")),
                    ..Default::default()
                }),
            }],
            groups: vec![HarnessRoleGroup {
                name: "default".to_owned(),
                roles: vec!["engineer".to_owned()],
            }],
            custom_prompts: vec![HarnessCustomPrompt {
                id: "summarize".to_owned(),
                text: "Summarize this".to_owned(),
            }],
        }),
        Event::HarnessRoleSelected(HarnessRoleSelected {
            role: "engineer".to_owned(),
            model: Some("openai/gpt-4.1".parse().expect("model id")),
            context_window: Some(128_000),
            baseline_params: Some(ModelParams::default()),
            model_params: ModelParams::default(),
        }),
        Event::HarnessContextUsageChanged(HarnessContextUsageChanged {
            input_tokens: Some(100),
            cached_tokens: Some(20),
            percent_used: Some(1),
        }),
        Event::HarnessProviderQuotaChanged(HarnessProviderQuotaChanged {
            provider: ProviderName::new("chatgpt"),
            profile_epoch: ProviderQuotaEpoch::parse("epoch-1").expect("epoch"),
            sequence: ProviderQuotaSequence::new(1),
            windows: Vec::new(),
            route_bindings: Vec::new(),
        }),
        Event::HarnessAgentContextUsageChanged(HarnessAgentContextUsageChanged {
            agent_id: agent_id("agent-1"),
            input_tokens: Some(100),
            cached_tokens: Some(20),
            context_window: Some(128_000),
            percent_used: Some(1),
        }),
        Event::AgentState(AgentStateChanged {
            agent_id: agent_id("agent-1"),
            state: AgentRuntimeState::Running,
        }),
        Event::HarnessEffortsAvailable(HarnessEffortsAvailable {
            capability: crate::ReasoningEffortCapability::mapped([
                NativeReasoningEffort::None,
                NativeReasoningEffort::Low,
            ]),
        }),
        Event::HarnessVerbositiesAvailable(HarnessVerbositiesAvailable {
            levels: vec![Verbosity::Low, Verbosity::Medium, Verbosity::High],
        }),
        Event::HarnessThinkingSummariesAvailable(HarnessThinkingSummariesAvailable {
            levels: vec![
                ThinkingSummary::Off,
                ThinkingSummary::Auto,
                ThinkingSummary::Concise,
                ThinkingSummary::Detailed,
            ],
        }),
        Event::UiRoleSelect(UiRoleSelect {
            role: "engineer".to_owned(),
        }),
        Event::UiAgentModelSelect(UiAgentModelSelect {
            session_id: test_session_id("s1"),
            target_agent_id: Some(agent_id("agent-1")),
            model: "openai/gpt-4.1".parse().expect("model id"),
        }),
        Event::UiAgentEffortSelect(UiAgentEffortSelect {
            session_id: test_session_id("s1"),
            target_agent_id: Some(agent_id("agent-1")),
            effort: Some("0.8".parse().expect("effort")),
        }),
        Event::UiRoleUpdate(UiRoleUpdate {
            role: "engineer".to_owned(),
            action: UiRoleUpdateAction::SetVerbosity {
                verbosity: Some(Verbosity::High),
            },
        }),
        Event::UiShellCommand(UiShellCommand {
            session_id: test_session_id("s1"),
            command_id: ShellCommandId::parse("shell-1")
                .expect("test identifier must satisfy its grammar"),
            command: "pwd".to_owned(),
            include_in_context: true,
            target_agent_id: Some(agent_id("agent-1")),
        }),
        Event::UiCreateAgent(UiCreateAgent {
            response_schema: Some(Box::new(serde_json::json!({"type":"array"}))),
            request_id: "test-create-request".to_owned(),
            literal: false,
            session_id: test_session_id("s1"),
            role: "engineer".to_owned(),
            model_override: Some("openai/gpt-4.1".parse().expect("model id")),
            effort_override: Some("0.8".parse().expect("effort")),
            metadata: vec![AgentInitialMetadata {
                key: "cwd".into(),
                value: CborValue::Text("/tmp".to_owned()),
                inheritable: true,
            }],
            initial_prompt: Some("hello".to_owned()),
            message_class: PromptMessageClass::User,
            originator: PromptOriginator::User,
            ctx_id: Some("ctx-create".to_owned()),
            parent_agent: Some(agent_id("parent_1")),
            ephemeral: false,
        }),
        Event::UiNavigateTree(UiNavigateTree {
            session_id: test_session_id("s1"),
            target_agent_id: Some(agent_id("agent-1")),
            target: UiTreeNavigationTarget::Root,
        }),
        Event::UiCompactRequest(UiCompactRequest {
            session_id: test_session_id("s1"),
            target_agent_id: Some(agent_id("agent-1")),
        }),
        Event::UiPromptDraft(UiPromptDraft {
            session_id: test_session_id("s1"),
            target_agent_id: Some(agent_id("agent-1")),
            text: Some("draft".to_owned()),
        }),
        Event::UiFocusChanged(UiFocusChanged {
            session_id: test_session_id("s1"),
            focused: true,
        }),
        Event::UiCancelPrompt(UiCancelPrompt {
            session_id: test_session_id("s1"),
            target_agent_id: Some(agent_id("agent-1")),
            agent_prompt_id: Some(test_agent_prompt_id("sp-1")),
        }),
        Event::UiRecallQueuedPrompt(UiRecallQueuedPrompt {
            recall_intent: None,
            session_id: test_session_id("s1"),
            target_agent_id: Some(agent_id("agent-1")),
        }),
        Event::UiSetAgentDisplayName(UiSetAgentDisplayName {
            session_id: test_session_id("s1"),
            agent_id: agent_id("agent-1"),
            display_name: "Main".to_owned(),
        }),
        Event::Osc1337SetUserVar(Osc1337SetUserVar {
            name: "tau_status".to_owned(),
            value: "ready".to_owned(),
        }),
        Event::TermBell(TermBell {}),
        Event::ShellCommandProgress(ShellCommandProgress {
            command_id: ShellCommandId::parse("shell-1")
                .expect("test identifier must satisfy its grammar"),
            stream: ShellStream::Stdout,
            chunk: "/tmp\n".to_owned(),
            target_agent_id: Some(agent_id("agent-1")),
        }),
        Event::ShellCommandFinished(ShellCommandFinished {
            command_id: ShellCommandId::parse("shell-1")
                .expect("test identifier must satisfy its grammar"),
            session_id: test_session_id("s1"),
            command: "pwd".to_owned(),
            include_in_context: true,
            target_agent_id: Some(agent_id("agent-1")),
            output: "/tmp\n".to_owned(),
            exit_code: Some(0),
            cancelled: false,
        }),
        Event::ShellCommandProgressReported(ShellCommandProgress {
            command_id: ShellCommandId::parse("shell-report-1")
                .expect("test identifier must satisfy its grammar"),
            stream: ShellStream::Stderr,
            chunk: "working\n".to_owned(),
            target_agent_id: Some(agent_id("agent-1")),
        }),
        Event::ShellCommandFinishedReported(ShellCommandFinished {
            command_id: ShellCommandId::parse("shell-report-1")
                .expect("test identifier must satisfy its grammar"),
            session_id: test_session_id("s1"),
            command: "pwd".to_owned(),
            include_in_context: true,
            target_agent_id: Some(agent_id("agent-1")),
            output: "/tmp\n".to_owned(),
            exit_code: Some(0),
            cancelled: false,
        }),
    ];
    let reports = events
        .iter()
        .filter_map(|event| match event.clone() {
            Event::MessageDelivered(value) => Some(Event::MessageDeliveredReported(
                value.with_publisher(RawMessagePublisherId::new("raw-claim")),
            )),
            Event::MessageEdited(value) => Some(Event::MessageEditedReported(
                value.with_publisher(RawMessagePublisherId::new("raw-claim")),
            )),
            Event::MessageDeleted(value) => Some(Event::MessageDeletedReported(
                value.with_publisher(RawMessagePublisherId::new("raw-claim")),
            )),
            Event::MessageMoved(value) => Some(Event::MessageMovedReported(
                value.with_publisher(RawMessagePublisherId::new("raw-claim")),
            )),
            Event::MessageReactionAdded(value) => Some(Event::MessageReactionAddedReported(
                value.with_publisher(RawMessagePublisherId::new("raw-claim")),
            )),
            Event::MessageReactionRemoved(value) => Some(Event::MessageReactionRemovedReported(
                value.with_publisher(RawMessagePublisherId::new("raw-claim")),
            )),
            Event::MessageSent(value) => Some(Event::MessageSentReported(
                value.with_publisher(RawMessagePublisherId::new("raw-claim")),
            )),
            Event::ProviderPromptSubmitted(value) => {
                Some(Event::ProviderPromptSubmittedReported(value))
            }
            Event::ProviderResponseUpdated(value) => {
                Some(Event::ProviderResponseUpdatedReported(value))
            }
            Event::ProviderResponseFinished(value) => {
                Some(Event::ProviderResponseFinishedReported(value.into()))
            }
            Event::ProviderCacheMissDiagnostic(value) => {
                Some(Event::ProviderCacheMissDiagnosticReported(value))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    events.extend(reports);
    events.push(Event::ProviderRetryPromptResultReported(
        ProviderRetryPromptResult {
            request_id: RetryPromptRequestId::parse("retry-representative").expect("retry id"),
            agent_prompt_id: test_agent_prompt_id("sp-1"),
            status: RetryPromptStatus::Accepted,
        },
    ));
    events
}

fn sample_session_started() -> Event {
    Event::SessionStarted(SessionStarted {
        session_id: test_session_id("s1"),
        reason: SessionStartReason::Initial,
    })
}

fn representative_input_messages() -> Vec<HarnessInputMessage> {
    vec![
        HarnessInputMessage::Hello(Hello {
            declaration_inspection: false,
            build_identity: None,
            protocol_version: PROTOCOL_VERSION,
            client_name: test_extension_name("provider"),
            client_kind: ClientKind::Provider,
            expected_session_id: None,
            capabilities: Default::default(),
        }),
        HarnessInputMessage::Subscribe(Subscribe {
            historical_selectors: Vec::new(),
            live_selectors: vec![
                EventSelector::Exact(EventName::UI_PROMPT_SUBMITTED),
                EventSelector::Prefix("tool.".to_owned()),
            ],
        }),
        HarnessInputMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Prefix("tool.".to_owned())],
            priority: InterceptionPriority::new(0),
        }),
        HarnessInputMessage::Ready(Ready {
            message: Some("ready".to_owned()),
        }),
        HarnessInputMessage::Disconnect(Disconnect {
            reason: Some("shutdown".to_owned()),
        }),
        HarnessInputMessage::ConfigError(ConfigError {
            message: "bad config".to_owned(),
        }),
        HarnessInputMessage::ExtensionNoticeRequest(ExtensionNoticeRequest {
            message: "provider connected".to_owned(),
            level: NoticeLevel::Info,
        }),
        HarnessInputMessage::Emit(Emit {
            event: Box::new(Event::ExtensionEvent(
                CustomEvent::try_new(
                    "demo.persist_progress".parse().expect("event name"),
                    Some(test_session_id("s1")),
                    CborValue::Text("working".to_owned()),
                )
                .expect("valid custom event"),
            )),
            persist: false,
        }),
        HarnessInputMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        }),
        HarnessInputMessage::GetAgentPromptCreated(GetAgentPromptCreated {
            request_id: "prompt-1".to_owned(),
            session_id: test_session_id("s1"),
            agent_prompt_id: test_agent_prompt_id("sp-1"),
        }),
        HarnessInputMessage::GetRenderedSystemPrompt(GetRenderedSystemPrompt {
            request_id: "render-system-prompt-1".to_owned(),
            role: "engineer".to_owned(),
        }),
        HarnessInputMessage::GetRenderedPrompt(GetRenderedPrompt {
            request_id: "render-prompt-1".to_owned(),
            role: Some("engineer".to_owned()),
            enable_agents_md: true,
        }),
        HarnessInputMessage::GetRenderedToolDefinitions(GetRenderedToolDefinitions {
            request_id: "render-tools-1".to_owned(),
            role: Some("engineer".to_owned()),
        }),
        HarnessInputMessage::GetCurrentSession(GetCurrentSession {
            request_id: "current-session-1".to_owned(),
        }),
        HarnessInputMessage::GetSessionAgentList(GetSessionAgentList {
            request_id: "agent-list-1".to_owned(),
            session_id: test_session_id("s1"),
            scope: SessionAgentListScope::History,
        }),
        HarnessInputMessage::UnloadSessionAgent(UnloadSessionAgent {
            request_id: "agent-unload-1".to_owned(),
            session_id: test_session_id("s1"),
            agent_id: agent_id("agent-1"),
        }),
        HarnessInputMessage::UiShutdownRequest(UiShutdownRequest {}),
        HarnessInputMessage::UiEnsureMainAgent,
        HarnessInputMessage::UiQuitRequest(UiQuitRequest {
            request_id: "quit-1".to_owned(),
            detach: true,
        }),
        HarnessInputMessage::UiTreeRequest(UiTreeRequest {
            session_id: test_session_id("s1"),
            target_agent_id: Some(agent_id("agent-1")),
        }),
        HarnessInputMessage::UiRetryExtensionRequest(UiRetryExtensionRequest {
            restart_running: true,
            extension_name: Some(ExtensionName::parse("tool-a").expect("valid extension name")),
        }),
        HarnessInputMessage::ExtensionDataRequest(ExtensionDataRequest {
            request_id: "ext-data-1".to_owned(),
            scope: ExtensionDataScope::Session,
            expected_session_id: None,
            op: ExtensionDataRequestOp::ReadFile {
                path: ExtensionDataPath::new("notes/state.cbor"),
            },
        }),
        HarnessInputMessage::ExternalAgentMessage(ExternalAgentMessageRequest {
            delivery_delay: Some(std::time::Duration::MAX),
            request_id: "external-1".to_owned(),
            message_id: AgentMessageId::parse("msg-external-1")
                .expect("test identifier must satisfy its grammar"),
            capability: "capability-1".to_owned(),
            sender_session_id: test_session_id("sender-session"),
            sender_id: agent_id("sender_agent"),
            recipient_session_id: test_session_id("recipient-session"),
            recipient: ExternalAgentMessageRecipient::Exact(agent_id("recipient_agent")),
            kind: AgentMessageKind::Message,
            sender_notice: Some(
                InterSessionNotice::new("sender guidance".to_owned()).expect("valid notice"),
            ),
            message: "hello external".to_owned().into(),
        }),
        HarnessInputMessage::ExternalAgentMessageAuth(ExternalAgentMessageAuthRequest {
            delivery_delay: Some(std::time::Duration::MAX),
            request_id: "external-auth-1".to_owned(),
            message_id: AgentMessageId::parse("msg-external-1")
                .expect("test identifier must satisfy its grammar"),
            capability: "capability-1".to_owned(),
            sender_session_id: test_session_id("sender-session"),
            sender_id: agent_id("sender_agent"),
            recipient_session_id: test_session_id("recipient-session"),
            recipient: ExternalAgentMessageRecipient::Exact(agent_id("recipient_agent")),
            kind: AgentMessageKind::Message,
            sender_notice: Some(
                InterSessionNotice::new("sender guidance".to_owned()).expect("valid notice"),
            ),
            message: "hello external".to_owned().into(),
        }),
    ]
}

fn representative_output_messages() -> Vec<HarnessOutputMessage> {
    vec![
        HarnessOutputMessage::Configure(Configure {
            purpose: crate::ConfigurePurpose::Runtime,
            blob_limits: Default::default(),
            harness_protocol_version: None,
            instance_name: crate::ExtensionName::parse("test-extension")
                .expect("test extension name must satisfy the identifier grammar"),
            tool_prefix: None,
            config: CborValue::Null,
            state_dir: Some(std::path::PathBuf::from("/tmp/tau/state/ext/demo")),
            secrets: std::collections::BTreeMap::new(),
            absent_optional_secrets: Default::default(),
            settings_files: Default::default(),
        }),
        HarnessOutputMessage::Disconnect(Disconnect {
            reason: Some("shutdown".to_owned()),
        }),
        HarnessOutputMessage::UiQuitDispositionChanged(UiQuitDispositionChanged {
            disposition: UiQuitDisposition::Detached,
        }),
        HarnessOutputMessage::Deliver(EventDelivery::live(
            UnixMicros::new(1_700_000_000_000_000),
            sample_session_started(),
        )),
        HarnessOutputMessage::Deliver(EventDelivery::replay(
            UnixMicros::new(1_700_000_000_000_000),
            sample_session_started(),
        )),
        HarnessOutputMessage::Deliver(EventDelivery::direct(Event::ExtensionEvent(
            CustomEvent::try_new(
                "demo.snapshot".parse().expect("event name"),
                Some(test_session_id("s1")),
                CborValue::Text("snapshot".to_owned()),
            )
            .expect("valid custom event"),
        ))),
        HarnessOutputMessage::Deliver(EventDelivery::live(
            UnixMicros::new(1_700_000_000_000_001),
            Event::AgentPromptFailed(AgentPromptFailed {
                recalled: false,
                request_id: "create-1".to_owned(),
                agent_id: agent_id("agent-1"),
                ctx_id: "prompt-1".to_owned(),
                stage: AgentPromptFailureStage::Preprocessing,
                message: "failed to load skill".to_owned(),
            }),
        )),
        HarnessOutputMessage::InterceptRequest(InterceptRequest {
            event: Box::new(sample_session_started()),
            persist: true,
        }),
        HarnessOutputMessage::AgentPromptCreatedResult(Box::new(AgentPromptCreatedResult {
            request_id: "prompt-1".to_owned(),
            prompt: None,
        })),
        HarnessOutputMessage::RenderedSystemPromptResult(Box::new(RenderedSystemPromptResult {
            request_id: "render-system-prompt-1".to_owned(),
            prompt: Some("You are helpful.".to_owned()),
            error: None,
        })),
        HarnessOutputMessage::RenderedPromptResult(Box::new(RenderedPromptResult {
            discovery_context: None,
            request_id: "render-prompt-1".to_owned(),
            prompt: Some("<message role=\"system\">\nYou are helpful.\n</message>\n".to_owned()),
            error: None,
        })),
        HarnessOutputMessage::RenderedToolDefinitionsResult(Box::new(
            RenderedToolDefinitionsResult {
                request_id: "render-tools-1".to_owned(),
                tools: Some(vec![ToolDefinition {
                    name: ToolName::new("read"),
                    model_visible_name: None,
                    description: Some("Read a file".to_owned()),
                    tool_type: ToolType::Function,
                    parameters: Some(serde_json::json!({"type": "object"})),
                    format: None,
                }]),
                hosted_tools: vec![HostedToolDefinition::WebSearch {
                    access: ProviderWebSearchAccess::Cached,
                    context_size: None,
                    allowed_domains: Vec::new(),
                }],
                warnings: Vec::new(),
                error: None,
            },
        )),
        HarnessOutputMessage::CurrentSessionResult(CurrentSessionResult {
            request_id: "current-session-1".to_owned(),
            session_id: test_session_id("s1"),
            project_root: std::path::PathBuf::from("/work/project"),
        }),
        HarnessOutputMessage::SessionAgentListResult(Box::new(SessionAgentListResult {
            request_id: "agent-list-1".to_owned(),
            session_id: test_session_id("s1"),
            result: SessionAgentListResultPayload::Ok {
                agents: vec![SessionAgentListEntry {
                    agent_id: agent_id("agent-1"),
                    lifecycle: SessionAgentLifecycle::Live {
                        runtime_state: AgentRuntimeState::Idle,
                        navigation_mode: AgentNavigationMode::Active,
                    },
                    persistence: SessionAgentPersistence::Durable,
                    facts: SessionAgentFacts::Available {
                        started_at: Some(UnixMicros::new(1_700_000_000_000_000)),
                        parent_agent: None,
                        role: "engineer".to_owned(),
                        display_name: Some("Agent one".to_owned()),
                    },
                    work_status: Some(
                        WorkStatusSnapshot::new(
                            AgentWorkStatusPhase::Working,
                            Some("testing roster status".to_owned()),
                        )
                        .expect("valid status"),
                    ),
                    turn_activity: Some(AgentTurnActivity::Idle),
                }],
            },
        })),
        HarnessOutputMessage::UnloadSessionAgentResult(UnloadSessionAgentResult {
            request_id: "agent-unload-1".to_owned(),
            session_id: test_session_id("s1"),
            agent_id: agent_id("agent-1"),
            outcome: UnloadSessionAgentOutcome::AgentBusy,
        }),
        HarnessOutputMessage::ExtensionDataResult(Box::new(ExtensionDataResult {
            request_id: "ext-data-1".to_owned(),
            result: ExtensionDataResultPayload::Ok {
                value: ExtensionDataValue::ListFiles {
                    entries: vec![ExtensionDataEntry {
                        path: ExtensionDataPath::new("notes/state.cbor"),
                        is_dir: false,
                        len: Some(3),
                    }],
                },
            },
        })),
        HarnessOutputMessage::ExternalAgentMessageResult(ExternalAgentMessageResult {
            review_recipient: None,
            request_id: "external-1".to_owned(),
            failure: None,
            recipient_id: Some(agent_id("recipient_agent")),
            started: false,
        }),
        HarnessOutputMessage::ExternalAgentMessageResult(ExternalAgentMessageResult {
            review_recipient: None,
            request_id: "external-no-receiver".to_owned(),
            failure: Some(ExternalAgentMessageFailure::NoInterSessionReceiver),
            recipient_id: None,
            started: false,
        }),
        HarnessOutputMessage::ExternalAgentMessageAuthResult(ExternalAgentMessageAuthResult {
            request_id: "external-auth-1".to_owned(),
            authorized: true,
            error: None,
        }),
    ]
}

/// All message facts remain distinct durable events, preserve universal and
/// opaque fields through both codecs, and require explicit opaque data on wire.
#[test]
fn message_fact_events_have_distinct_required_v11_wire_shapes() {
    let facts = representative_events()
        .into_iter()
        .filter(|event| event.message_agent_target().is_some())
        .collect::<Vec<_>>();
    assert_eq!(facts.len(), 7);
    for mut fact in facts {
        if let Event::MessageDelivered(message) = &mut fact {
            message.source_locator = Some("bridge/room".parse().expect("locator"));
            message.message_options = vec!["reply_to".into(), "thread".into()];
        }
        assert!(fact.defaults_to_persist());
        let json = serde_json::to_value(&fact).expect("serialize fact to JSON");
        assert!(
            json["payload"].get("extension_data").is_some(),
            "opaque data is required for {}",
            fact.name()
        );
        let decoded: Event = serde_json::from_value(json.clone()).expect("decode fact from JSON");
        assert_eq!(decoded, fact);
        if matches!(fact, Event::MessageDelivered(_)) {
            let mut missing_optional = json.clone();
            let payload = missing_optional
                .get_mut("payload")
                .and_then(serde_json::Value::as_object_mut)
                .expect("delivered payload");
            assert!(payload.remove("message_options").is_some());
            payload
                .get_mut("sender")
                .and_then(serde_json::Value::as_object_mut)
                .expect("sender")
                .remove("sender_auth");
            payload
                .get_mut("conversation")
                .and_then(serde_json::Value::as_object_mut)
                .expect("conversation")
                .remove("alias");
            let decoded: Event =
                serde_json::from_value(missing_optional).expect("optional prompt metadata");
            let Event::MessageDelivered(decoded) = decoded else {
                panic!("delivered fact");
            };
            assert!(decoded.message_options.is_empty());
            assert_eq!(decoded.sender.sender_auth, None);
            assert_eq!(
                decoded
                    .conversation
                    .and_then(|conversation| conversation.alias),
                None
            );
        }
        let encoded = encode_message_to_vec(&HarnessInputMessage::emit(fact.clone()))
            .expect("encode fact frame");
        assert_eq!(
            decode_harness_input_from_slice(&encoded).expect("decode fact frame"),
            HarnessInputMessage::emit(fact)
        );

        let mut missing = json;
        missing
            .get_mut("payload")
            .and_then(serde_json::Value::as_object_mut)
            .expect("fact payload")
            .remove("extension_data");
        assert!(serde_json::from_value::<Event>(missing).is_err());
    }
}

/// Message bridges publish transient report names while the harness alone
/// converts those reports into the existing canonical fact names.
#[test]
fn message_reports_are_transient_and_convert_to_canonical_facts() {
    fn reported(fact: Event, claim: &str) -> Event {
        let raw = || RawMessagePublisherId::new(claim);
        match fact {
            Event::MessageDelivered(value) => {
                Event::MessageDeliveredReported(value.with_publisher(raw()))
            }
            Event::MessageEdited(value) => {
                Event::MessageEditedReported(value.with_publisher(raw()))
            }
            Event::MessageDeleted(value) => {
                Event::MessageDeletedReported(value.with_publisher(raw()))
            }
            Event::MessageMoved(value) => Event::MessageMovedReported(value.with_publisher(raw())),
            Event::MessageReactionAdded(value) => {
                Event::MessageReactionAddedReported(value.with_publisher(raw()))
            }
            Event::MessageReactionRemoved(value) => {
                Event::MessageReactionRemovedReported(value.with_publisher(raw()))
            }
            Event::MessageSent(value) => Event::MessageSentReported(value.with_publisher(raw())),
            _ => unreachable!("message fixture is canonical"),
        }
    }

    let canonical = representative_events()
        .into_iter()
        .filter(|event| event.message_agent_target().is_some())
        .collect::<Vec<_>>();
    assert_eq!(canonical.len(), 7);
    for fact in canonical {
        let report = reported(fact.clone(), "bridge-main");
        assert!(report.is_message_report());
        assert!(!report.defaults_to_persist());
        assert!(report.name().to_string().ends_with("_reported"));
        assert_eq!(
            report.into_stamped_canonical_message_fact(
                MessagePublisherId::parse("bridge-main").expect("canonical publisher"),
            ),
            Some(fact.clone())
        );

        for invalid_claim in [
            "other-bridge",
            "bad publisher",
            "control\u{1f}",
            "c1\u{80}",
            "unicode-☃",
        ] {
            let invalid = reported(fact.clone(), invalid_claim);
            let json = serde_json::to_vec(&invalid).expect("encode raw report as JSON");
            let decoded_json: Event =
                serde_json::from_slice(&json).expect("decode raw report from JSON");
            assert_eq!(decoded_json, invalid);

            let mut cbor = Vec::new();
            ciborium::into_writer(&invalid, &mut cbor).expect("encode raw report as CBOR");
            let decoded_cbor: Event =
                ciborium::from_reader(cbor.as_slice()).expect("decode raw report from CBOR");
            assert_eq!(decoded_cbor, invalid);

            let publisher = MessagePublisherId::parse("bridge-main").expect("canonical publisher");
            assert_eq!(invalid.into_stamped_canonical_message_fact(publisher), None);
        }
    }
}

/// Ensures every representative first-party event keeps its serde tag,
/// `EventName` constant, `Event::name()` dispatch, and default durability in
/// sync. Keep serialized event tags, parsed names, and `Event::name()`
/// synchronized.
#[test]
fn first_party_event_wire_tags_match_event_names_and_persistence() {
    let events = representative_events();
    let mut seen = path_std_collections::BTreeSet::new();
    for event in events {
        if matches!(event, Event::ExtensionEvent(_)) {
            continue;
        }
        let name = event.name();
        let wire = serde_json::to_value(&event).expect("serialize event");
        let tag = wire
            .get("event")
            .and_then(serde_json::Value::as_str)
            .expect("event tag");

        assert_eq!(tag, name.to_string(), "wire tag and Event::name diverged");
        assert_eq!(tag.parse::<EventName>(), Ok(name.clone()));
        assert_eq!(
            event.defaults_to_persist(),
            expected_default_persist(&event),
            "unexpected default persistence setting for {tag}"
        );
        assert!(seen.insert(tag.to_owned()), "duplicate sample for {tag}");
    }

    assert_eq!(seen, expected_first_party_event_names());
}

/// Ensures every discovery event preserves its complete nested wire
/// payload through JSON and CBOR, including both effective-skill source kinds.
#[test]
fn discovery_snapshot_events_round_trip_complete_wire_payloads() {
    let events = representative_events()
        .into_iter()
        .filter(|event| {
            matches!(
                event,
                Event::ExtensionSessionDiscoverySnapshotDeclared(_)
                    | Event::ExtensionAgentDiscoverySnapshotDeclared(_)
                    | Event::AgentInitializationContextSet(_)
                    | Event::HarnessAgentContextInitialized(_)
                    | Event::HarnessAgentDiscoveryRefreshRequested(_)
                    | Event::HarnessSessionSkillsAvailable(_)
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(events.len(), 6);

    for event in events {
        let json = serde_json::to_vec(&event).expect("encode discovery event as JSON");
        assert_eq!(
            serde_json::from_slice::<Event>(&json).expect("decode discovery event from JSON"),
            event
        );

        let mut cbor = Vec::new();
        ciborium::into_writer(&event, &mut cbor).expect("encode discovery event as CBOR");
        assert_eq!(
            ciborium::from_reader::<Event, _>(cbor.as_slice())
                .expect("decode discovery event from CBOR"),
            event
        );
    }
}

/// Ensures sampled modification times use an explicit signed-microsecond wire
/// value and optional empty replacement fields remain representable.
#[test]
fn discovery_snapshot_timestamp_and_empty_replacement_wire_shapes_are_stable() {
    for micros in [-1, 0, 1] {
        let candidate = DiscoverySkillCandidate {
            scope: DiscoveryScope::Other,
            visibility: Default::default(),
            name: "sample".into(),
            description: "sample".to_owned(),
            file_path: "/sample/SKILL.md".into(),
            add_to_prompt: false,
            user_invocable: true,
            disable_model_invocation: false,
            argument_hint: None,
            sampled_modified: Some(DiscoveryModifiedMicros::new(micros)),
        };
        let json = serde_json::to_value(&candidate).expect("serialize timestamp candidate");
        assert_eq!(json["sampled_modified"], micros);
        assert_eq!(
            serde_json::from_value::<DiscoverySkillCandidate>(json).expect("deserialize candidate"),
            candidate
        );
    }

    let absent = DiscoverySkillCandidate {
        scope: DiscoveryScope::Other,
        visibility: Default::default(),
        name: "sample".into(),
        description: "sample".to_owned(),
        file_path: "/sample/SKILL.md".into(),
        add_to_prompt: false,
        user_invocable: true,
        disable_model_invocation: false,
        argument_hint: None,
        sampled_modified: None,
    };
    let absent_json = serde_json::to_value(&absent).expect("serialize absent timestamp");
    assert!(absent_json.get("sampled_modified").is_none());
    let mut old_json = absent_json.clone();
    old_json
        .as_object_mut()
        .expect("object")
        .remove("visibility");
    assert_eq!(
        serde_json::from_value::<DiscoverySkillCandidate>(old_json)
            .expect("old candidate")
            .visibility,
        ContextVisibility::default(),
    );
    let mut restricted = absent.clone();
    restricted.visibility.only_roles = Some(Vec::new());
    let encoded = serde_json::to_value(&restricted).expect("encode restricted");
    assert_eq!(encoded["visibility"]["only-roles"], serde_json::json!([]));
    assert!(
        !serde_json::from_value::<DiscoverySkillCandidate>(encoded)
            .expect("decode restricted")
            .visibility
            .allows("engineer", "engineer")
    );

    let empty = Event::AgentInitializationContextSet(AgentInitializationContextSet {
        discovery_items: Vec::new(),
        discovery_revision: 0,
        discovery_refreshes: Vec::new(),
        discovery_diagnostics: Vec::new(),
        session_id: test_session_id("s1"),
        agent_id: agent_id("agent-1"),
        agent_initialization_id: AgentInitializationId::parse("init-empty")
            .expect("test identifier must be valid"),
        agents_message: None,
        effective_skills: Vec::new(),
        agents_files: Vec::new(),
    });
    let json = serde_json::to_vec(&empty).expect("serialize empty replacement as JSON");
    assert_eq!(
        serde_json::from_slice::<Event>(&json).expect("deserialize empty replacement from JSON"),
        empty
    );
    let mut cbor = Vec::new();
    ciborium::into_writer(&empty, &mut cbor).expect("serialize empty replacement as CBOR");
    assert_eq!(
        ciborium::from_reader::<Event, _>(cbor.as_slice())
            .expect("deserialize empty replacement from CBOR"),
        empty
    );
}

/// Older agent projections lack the complete eligible set; decoding must leave
/// it empty so completion cannot accidentally substitute role-neutral skills.
#[test]
fn context_agent_projection_omitted_eligible_set_is_empty() {
    let projection: HarnessAgentContextInitialized = serde_json::from_value(serde_json::json!({
        "session_id": "s1",
        "agent_id": "agent-1",
        "agent_initialization_id": "init-1",
        "listed_skills": [],
        "agents_files": []
    }))
    .expect("older projection");
    assert!(projection.effective_skills.is_empty());
}

fn expected_default_persist(event: &Event) -> bool {
    !event.is_message_report()
        && !matches!(
            event,
            Event::ToolRegistrationDeclared(_)
                | Event::ToolUnregistrationDeclared(_)
                | Event::ToolRegister(_)
                | Event::ToolUnregister(_)
                | Event::ToolResultReported(_)
                | Event::ToolErrorReported(_)
                | Event::ToolCancelledReported(_)
                | Event::ToolCancelled(_)
                | Event::ToolResultDisplay(_)
                | Event::ToolBackgroundResultDisplay(_)
                | Event::ProviderModelsDeclared(_)
                | Event::ProviderModelsUpdated(_)
                | Event::ProviderModelDeclarationDiagnostic(_)
                | Event::ProviderPromptSubmittedReported(_)
                | Event::ProviderResponseUpdatedReported(_)
                | Event::ProviderResponseFinishedReported(_)
                | Event::ProviderRetryPromptResultReported(_)
                | Event::ProviderCacheMissDiagnosticReported(_)
                | Event::ProviderResponseUpdated(_)
                | Event::ProviderPromptSubmitted(_)
                | Event::ProviderQuotaReplaceReported(_)
                | Event::ProviderQuotaPatchReported(_)
                | Event::ProviderQuotaClearReported(_)
                | Event::HarnessProviderQuotaChanged(_)
                | Event::AgentWatchesUpdated(_)
                | Event::AgentAttentionRequested(_)
                | Event::AgentStatsUpdated(_)
                | Event::AgentRuntimeUnavailable(_)
                | Event::HarnessAgentContextInitialized(_)
                | Event::HarnessAgentDiscoveryRefreshRequested(_)
                | Event::HarnessSessionSkillsAvailable(_)
                | Event::AgentReplayComplete(_)
                | Event::AgentTimerPresetsAbandoned(_)
                | Event::SessionReplayComplete(_)
                | Event::ToolProgressReported(_)
                | Event::ToolProgress(_)
                | Event::ToolError(_)
                | Event::ActionSchemaDeclared(_)
                | Event::ActionSchemaPublished(_)
                | Event::ActionInvoke(_)
                | Event::ActionResultReported(_)
                | Event::ActionResult(_)
                | Event::ActionErrorReported(_)
                | Event::ActionError(_)
                | Event::ExtPromptFragmentPublish(_)
                | Event::ExtensionSessionDiscoverySnapshotDeclared(_)
                | Event::ExtensionAgentDiscoverySnapshotDeclared(_)
                | Event::ExtensionSessionContextProviderRegister(_)
                | Event::ExtensionSessionContextReady(_)
                | Event::ExtensionContextProviderRegister(_)
                | Event::ExtensionContextReady(_)
                | Event::ExtAgentContextPublish(_)
                | Event::ExtInternalPromptSubmitRequest(_)
                | Event::StartAgentRequest(_)
                | Event::StartAgentAccepted(_)
                | Event::AgentStartFailed(_)
                | Event::AgentMetadataSetRequest(_)
                | Event::AgentMetadataUnsetRequest(_)
                | Event::ShellCommandProgressReported(_)
                | Event::ShellCommandProgress(_)
                | Event::ShellCommandFinishedReported(_)
                | Event::UiPromptSubmitted(_)
                | Event::UiAgentEffortSelect(_)
                | Event::AgentPromptQueued(_)
                | Event::AgentPromptRecalled(_)
                | Event::AgentPromptRejected(_)
                | Event::AgentPromptCreated(_)
                | Event::AgentPromptStarted(_)
                | Event::AgentPromptTerminated(_)
                | Event::AgentPromptPrewarmRequested(_)
                | Event::AgentState(_)
                | Event::UiCompactRequest(_)
                | Event::UiCreateAgent(_)
                | Event::UiPromptDraft(_)
                | Event::UiFocusChanged(_)
                | Event::UiSetAgentDisplayName(_)
        )
}

fn expected_first_party_event_names() -> std::collections::BTreeSet<String> {
    [
        "action.error",
        "action.error_reported",
        "action.invoke",
        "action.result",
        "action.result_reported",
        "action.schema_declared",
        "action.schema_published",
        "agent.compaction_triggered",
        "agent.attention_requested",
        "agent.compacted",
        "agent.compaction_archive_ready",
        "agent.display_name_set",
        "agent.exec_final",
        "agent.head_moved",
        "agent.inference_dispatch_started",
        "agent.initialization_context_set",
        "agent.timer_presets_applied",
        "agent.timer_presets_abandoned",
        "agent.message_received",
        "agent.peer_message_review_updated",
        "agent.message_sent",
        "agent.metadata_set",
        "agent.metadata_set_request",
        "agent.metadata_unset",
        "agent.metadata_unset_request",
        "agent.prompt_created",
        "agent.prompt_prewarm_requested",
        "agent.prompt_queued",
        "agent.prompt_recalled",
        "agent.prompt_rejected",
        "agent.prompt_started",
        "agent.prompt_steered",
        "agent.prompt_submitted",
        "agent.prompt_terminated",
        "agent.replay_complete",
        "agent.runtime_unavailable",
        "agent.start_accepted",
        "agent.start_failed",
        "agent.start_request",
        "agent.start_result",
        "agent.started",
        "agent.standalone_compaction_failed",
        "agent.standalone_compaction_started",
        "agent.state",
        "agent.stats_updated",
        "agent.user_message_injected",
        "agent.watches_updated",
        "extension.agent_context_publish",
        "extension.agent_discovery_snapshot_declared",
        "extension.context_provider_register",
        "extension.context_ready",
        "extension.prompt_fragment_publish",
        "extension.internal_prompt_submit_request",
        "extension.ready",
        "extension.restarting",
        "extension.session_context_provider_register",
        "extension.session_context_ready",
        "extension.session_discovery_snapshot_declared",
        "extension.starting",
        "extension.exited",
        "harness.agent_context_usage_changed",
        "harness.agent_context_initialized",
        "harness.agent_discovery_refresh_requested",
        "harness.context_usage_changed",
        "harness.efforts_available",
        "harness.models_available",
        "harness.notice",
        "harness.provider_quota_changed",
        "harness.role_selected",
        "harness.roles_available",
        "harness.session_dir",
        "harness.session_skills_available",
        "harness.thinking_summaries_available",
        "harness.ui_dir",
        "harness.verbosities_available",
        "message.deleted",
        "message.deleted_reported",
        "message.moved",
        "message.moved_reported",
        "message.delivered",
        "message.delivered_reported",
        "message.edited",
        "message.edited_reported",
        "message.reaction_added",
        "message.reaction_added_reported",
        "message.reaction_removed",
        "message.reaction_removed_reported",
        "message.sent",
        "message.sent_reported",
        "provider.cache_miss_diagnostic",
        "provider.cache_miss_diagnostic_reported",
        "provider.model_declaration_diagnostic",
        "provider.models_declared",
        "provider.models_updated",
        "provider.prompt_submitted",
        "provider.prompt_submitted_reported",
        "provider.quota_clear_reported",
        "provider.quota_patch_reported",
        "provider.quota_replace_reported",
        "provider.response_finished",
        "provider.response_finished_reported",
        "provider.response_updated",
        "provider.response_updated_reported",
        "provider.retry_prompt_result_reported",
        "provider.tool_error",
        "provider.tool_result",
        "session.agent_loaded",
        "session.agent_unloaded",
        "session.channel_route_changed",
        "session.peer_consent_changed",
        "session.peer_lane_changed",
        "session.replay_complete",
        "session.shutdown",
        "session.started",
        "shell.command_finished",
        "shell.command_finished_reported",
        "shell.command_progress",
        "shell.command_progress_reported",
        "term.bell",
        "term.osc1337_set_user_var",
        "tool.background_error",
        "tool.background_result",
        "tool.background_result_display",
        "tool.cancel_request",
        "tool.cancelled",
        "tool.cancelled_reported",
        "tool.error",
        "tool.error_reported",
        "tool.progress",
        "tool.progress_reported",
        "tool.registration_declared",
        "tool.register",
        "tool.rejected",
        "tool.request",
        "tool.result",
        "tool.result_display",
        "tool.result_reported",
        "tool.started",
        "tool.unregistration_declared",
        "tool.unregister",
        "ui.agent_model_select",
        "ui.agent_effort_select",
        "ui.cancel_prompt",
        "ui.compact_request",
        "ui.create_agent",
        "ui.focus_changed",
        "ui.navigate_tree",
        "ui.prompt_draft",
        "ui.prompt_submitted",
        "ui.recall_queued_prompt",
        "ui.role_select",
        "ui.role_update",
        "ui.set_agent_display_name",
        "ui.shell_command",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}

/// Ensures parsed event names reject malformed segment structure so custom
/// events cannot enter routing with malformed dotted names.
#[test]
fn event_name_rejects_empty_segments() {
    for name in [".progress", "demo.", ".", "demo.extra.progress"] {
        assert!(name.parse::<EventName>().is_err());
    }

    assert!("demo.progress".parse::<EventName>().is_ok());
}

/// Constructor and wire names are interchangeable as exact subscription keys.
#[test]
fn event_name_constructor_matches_wire_identity() {
    let notice = EventName::new(EventCategory::Other("harness".into()), "notice");
    assert_eq!(notice, EventName::HARNESS_NOTICE);

    let category = EventCategory::Other("example".into());
    let custom = EventName::new(category.clone(), "notice");
    assert_eq!(custom.category(), &category);

    for (name, wire) in [
        (notice, "\"harness.notice\""),
        (custom, "\"example.notice\""),
    ] {
        assert_eq!(
            serde_json::to_string(&name).expect("serialize event name"),
            wire
        );
        let decoded: EventName = serde_json::from_str(wire).expect("deserialize event name");
        assert_eq!(name, decoded);
        assert!(path_std_collections::HashSet::from([name]).contains(&decoded));
    }
}

/// Ensures agent-message event variants report stable event names and
/// persistence defaults.
#[test]
fn agent_message_events_have_names_and_persistence_defaults() {
    let sent = Event::AgentMessageSent(AgentMessageSent {
        peer_address: None,
        review_recipient: None,
        message_id: AgentMessageId::parse("msg-1")
            .expect("test identifier must satisfy its grammar"),
        sender_id: agent_id("engineer_abcd1234"),
        recipient: AgentMessageRecipient::Agent {
            agent_id: agent_id("recipient_agent"),
        },
        kind: AgentMessageKind::Message,
        sender_notice: None,
        message: "hello".to_owned().into(),
    });
    assert_eq!(sent.name(), EventName::AGENT_MESSAGE_SENT);
    assert_eq!(sent.name().to_string(), "agent.message_sent");
    assert!(sent.defaults_to_persist());

    let received = Event::AgentMessageReceived(AgentMessageReceived {
        delivery_delay: None,
        peer_address: None,
        intended_recipient: None,
        route_request: None,
        peer_review: None,
        message_id: AgentMessageId::parse("msg-2")
            .expect("test identifier must satisfy its grammar"),
        sender_id: agent_id("engineer_abcd1234"),
        sender_session_id: None,
        cli_origin: None,
        recipient_id: agent_id("reviewer_efgh5678"),
        kind: AgentMessageKind::Message,
        watch_provider_status: None,
        watch_work_status: None,
        watch_long_wait: None,
        watch_lifecycle: None,
        sender_notice: None,
        recipient_notice: None,
        message: "hello back".to_owned().into(),
    });
    assert_eq!(received.name(), EventName::AGENT_MESSAGE_RECEIVED);
    assert_eq!(received.name().to_string(), "agent.message_received");
    assert!(received.defaults_to_persist());
}

/// The removed user recipient must not decode as a durable sender projection;
/// accepting it would preserve an unsupported routing contract during replay.
#[test]
fn agent_message_sent_rejects_user_recipient() {
    let encoded = serde_json::json!({
        "message_id": "msg-user-recipient",
        "sender_id": "engineer_abcd1234",
        "recipient": {"kind": "user"},
        "message": "hello"
    });

    assert!(serde_json::from_value::<AgentMessageSent>(encoded).is_err());
}

/// Ensures legacy agent-message payloads omit the default message kind but
/// preserve non-default watch notifications.
#[test]
fn agent_message_kind_defaults_and_serializes_only_when_non_default() {
    let legacy: AgentMessageReceived = serde_json::from_value(serde_json::json!({
        "message_id": "msg-legacy",
        "sender_id": "engineer_abcd1234",
        "recipient_id": "reviewer_efgh5678",
        "message": "hello"
    }))
    .expect("legacy message without kind decodes");
    assert_eq!(legacy.kind, AgentMessageKind::Message);
    assert_eq!(legacy.sender_notice, None);
    assert_eq!(legacy.recipient_notice, None);
    assert_eq!(legacy.cli_origin, None);

    let explicit_message = AgentMessageReceived {
        delivery_delay: None,
        peer_address: None,
        intended_recipient: None,
        route_request: None,
        peer_review: None,
        message_id: AgentMessageId::parse("msg-message")
            .expect("test identifier must satisfy its grammar"),
        sender_id: agent_id("engineer_abcd1234"),
        sender_session_id: None,
        cli_origin: None,
        recipient_id: agent_id("reviewer_efgh5678"),
        kind: AgentMessageKind::Message,
        watch_provider_status: None,
        watch_work_status: None,
        watch_long_wait: None,
        watch_lifecycle: None,
        sender_notice: None,
        recipient_notice: None,
        message: "hello".to_owned().into(),
    };
    let message_json = serde_json::to_value(&explicit_message).expect("serialize message");
    assert_eq!(message_json.get("kind"), None);
    assert_eq!(message_json.get("sender_notice"), None);
    assert_eq!(message_json.get("recipient_notice"), None);

    let noticed_message = AgentMessageReceived {
        sender_session_id: Some(test_session_id("sender-session")),
        sender_notice: Some(
            InterSessionNotice::new("sender guidance".to_owned()).expect("valid notice"),
        ),
        recipient_notice: Some(
            InterSessionNotice::new("recipient guidance".to_owned()).expect("valid notice"),
        ),
        ..explicit_message.clone()
    };
    let noticed_json = serde_json::to_value(&noticed_message).expect("serialize notices");
    assert_eq!(
        noticed_json["sender_notice"],
        serde_json::json!("sender guidance")
    );
    assert_eq!(
        noticed_json["recipient_notice"],
        serde_json::json!("recipient guidance")
    );

    let watch_response = AgentMessageReceived {
        kind: AgentMessageKind::WatchResponse,
        ..explicit_message
    };
    let watch_json = serde_json::to_value(&watch_response).expect("serialize watch response");
    assert_eq!(watch_json["kind"], serde_json::json!("watch_response"));

    let watch_prompt = AgentMessageReceived {
        kind: AgentMessageKind::WatchPrompt,
        ..watch_response
    };
    let prompt_json = serde_json::to_value(&watch_prompt).expect("serialize watch prompt");
    assert_eq!(prompt_json["kind"], serde_json::json!("watch_prompt"));
}

/// Ensures representative harness input/output messages round-trip through the
/// CBOR codec.
#[test]
fn representative_directional_messages_round_trip_through_cbor() {
    for message in representative_input_messages() {
        let encoded = encode_harness_input_to_vec(&message).expect("input should encode");
        let decoded = decode_harness_input_from_slice(&encoded).expect("input should decode");
        assert_eq!(decoded, message);
    }

    for message in representative_output_messages() {
        let encoded = encode_harness_output_to_vec(&message).expect("output should encode");
        let decoded = decode_harness_output_from_slice(&encoded).expect("output should decode");
        assert_eq!(decoded, message);
    }
}

/// Saved-agent unload control messages and every terminal outcome keep exact
/// wire spellings.
#[test]
fn saved_agent_unload_wire_contract_is_exact() {
    let request = HarnessInputMessage::UnloadSessionAgent(UnloadSessionAgent {
        request_id: "request-1".to_owned(),
        session_id: test_session_id("session-1"),
        agent_id: agent_id("agent-1"),
    });
    assert_eq!(
        serde_json::to_value(&request).expect("serialize request"),
        serde_json::json!({
            "message": "unload_session_agent",
            "payload": {
                "request_id": "request-1",
                "session_id": "session-1",
                "agent_id": "agent-1"
            }
        })
    );
    let outcomes = [
        UnloadSessionAgentOutcome::Unloaded,
        UnloadSessionAgentOutcome::StaleSession,
        UnloadSessionAgentOutcome::MembershipUnavailable,
        UnloadSessionAgentOutcome::AgentNotFound,
        UnloadSessionAgentOutcome::UnsupportedEphemeral,
        UnloadSessionAgentOutcome::AlreadyUnloaded,
        UnloadSessionAgentOutcome::AlreadyUnloading,
        UnloadSessionAgentOutcome::AgentUnavailable,
        UnloadSessionAgentOutcome::AgentBusy,
        UnloadSessionAgentOutcome::TransitionRejected,
    ];
    for outcome in outcomes {
        let response = HarnessOutputMessage::UnloadSessionAgentResult(UnloadSessionAgentResult {
            request_id: "request-1".to_owned(),
            session_id: test_session_id("session-1"),
            agent_id: agent_id("agent-1"),
            outcome,
        });
        let value = serde_json::to_value(&response).expect("serialize response");
        assert_eq!(value["message"], "unload_session_agent_result");
        assert_eq!(value["payload"]["outcome"], outcome.as_str());
        let decoded: HarnessOutputMessage =
            serde_json::from_value(value).expect("decode exact response");
        assert_eq!(decoded, response);
    }
    let decoded: HarnessInputMessage = serde_json::from_value(
        serde_json::to_value(request.clone()).expect("serialize exact request"),
    )
    .expect("decode exact request");
    assert_eq!(decoded, request);
}

/// Pre-materialization prompt failures are live runtime terminals and must
/// never enter semantic persistence or replay.
#[test]
fn initial_prompt_failure_is_transient() {
    let event = Event::AgentPromptFailed(AgentPromptFailed {
        recalled: false,
        request_id: "create-1".to_owned(),
        agent_id: agent_id("agent-1"),
        ctx_id: "prompt-1".to_owned(),
        stage: AgentPromptFailureStage::Canceled,
        message: "initial prompt was recalled".to_owned(),
    });
    assert!(!event.defaults_to_persist());
    assert_eq!(event.name(), EventName::AGENT_PROMPT_FAILED);
}

/// Created and rejected create-agent results retain their owned,
/// requester-facing event tags and complete closed payloads across JSON wire
/// decoding.
#[test]
fn ui_create_agent_result_created_and_rejected_wire_fixtures() {
    let fixtures = [
        (
            Event::UiCreateAgentResult(UiCreateAgentResult {
                request_id: "create-ok".to_owned(),
                session_id: test_session_id("session-1"),
                outcome: UiCreateAgentOutcome::Created {
                    agent_id: agent_id("agent-1"),
                    initial_prompt: UiCreateAgentInitialPrompt::Queued,
                },
            }),
            serde_json::json!({
                "event": "ui.create_agent_result",
                "payload": {
                    "request_id": "create-ok",
                    "session_id": "session-1",
                    "outcome": {
                        "status": "created",
                        "agent_id": "agent-1",
                        "initial_prompt": "queued"
                    }
                }
            }),
        ),
        (
            Event::UiCreateAgentResult(UiCreateAgentResult {
                request_id: "create-rejected".to_owned(),
                session_id: test_session_id("session-1"),
                outcome: UiCreateAgentOutcome::Rejected {
                    reason: UiCreateAgentRejection::RoleUnavailable,
                    message: "unknown role".to_owned(),
                    agent_id: None,
                },
            }),
            serde_json::json!({
                "event": "ui.create_agent_result",
                "payload": {
                    "request_id": "create-rejected",
                    "session_id": "session-1",
                    "outcome": {
                        "status": "rejected",
                        "reason": "role_unavailable",
                        "message": "unknown role"
                    }
                }
            }),
        ),
    ];
    for (event, fixture) in fixtures {
        assert_eq!(
            serde_json::to_value(&event).expect("encode fixture"),
            fixture
        );
        assert_eq!(
            serde_json::from_value::<Event>(fixture).expect("decode fixture"),
            event
        );
    }
}

/// Ensures semantic watch DTOs retain their approved closed wire shapes.
#[test]
fn semantic_watch_notifications_round_trip_with_closed_phases() {
    let status = AgentWatchWorkStatusNotification {
        session_id: test_session_id("session-1"),
        subscription_id: "watch-1".to_owned(),
        status_epoch: crate::AgentWorkStatusEpoch::from_raw(4),
        work_status: WorkStatusSnapshot::new(
            AgentWorkStatusPhase::Working,
            Some("trace restore".to_owned()),
        )
        .expect("canonical work status"),
        initial: false,
    };
    let value = serde_json::to_value(&status).expect("serialize work status");
    assert_eq!(value["work_status"]["phase"], "working");
    assert_eq!(
        serde_json::from_value::<AgentWatchWorkStatusNotification>(value.clone())
            .expect("decode canonical work status"),
        status
    );
    assert!(
        serde_json::from_value::<AgentWatchWorkStatusNotification>(serde_json::json!({
            "session_id": "session-1",
            "subscription_id": "watch-1",
            "status_epoch": 4,
            "work_status": { "phase": "invented", "title": "trace restore" },
            "initial": false
        }))
        .is_err()
    );

    let wait = AgentWatchLongWaitNotification {
        session_id: test_session_id("session-1"),
        subscription_id: "watch-1".to_owned(),
        status_epoch: crate::AgentWorkStatusEpoch::from_raw(4),
        threshold_minutes: 30,
    };
    let decoded: AgentWatchLongWaitNotification =
        serde_json::from_value(serde_json::to_value(&wait).expect("serialize long wait"))
            .expect("decode long wait");
    assert_eq!(decoded, wait);
}

/// Watch-status decoding rejects malformed phase/title combinations with one
/// bounded diagnostic instead of exposing invalid live payloads to consumers.
#[test]
fn watch_work_status_wire_rejects_malformed_phase_title_with_bounded_diagnostic() {
    let malformed_title = "x".repeat(1_024);
    let wire = serde_json::json!({
        "session_id": "session-1",
        "subscription_id": "watch-1",
        "status_epoch": 4,
        "work_status": { "phase": "unreported", "title": malformed_title },
        "initial": false,
    });

    let error = serde_json::from_value::<AgentWatchWorkStatusNotification>(wire)
        .expect_err("malformed live work-status notification must fail decoding");
    let diagnostic = error.to_string();
    assert!(
        diagnostic.contains("work-status title must be absent"),
        "diagnostic must identify the rejected watch-status shape: {diagnostic}"
    );
    assert!(
        !diagnostic.contains(&malformed_title),
        "diagnostic must not echo unbounded malformed metadata"
    );
    assert!(
        diagnostic.len() < 256,
        "diagnostic must remain bounded: {diagnostic}"
    );
}

/// Ensures semantic generation wrappers retain their previous scalar CBOR
/// representation at protocol and durable boundaries.
#[test]
fn semantic_generation_wrappers_preserve_scalar_cbor() {
    let raw = 17_u64;
    let raw_cbor = encode_message_to_vec(&raw).expect("encode raw generation");
    assert_eq!(
        encode_message_to_vec(&AgentOuterTurnGeneration::from_raw(raw))
            .expect("encode outer-turn generation"),
        raw_cbor
    );
    assert_eq!(
        encode_message_to_vec(&AgentWorkStatusEpoch::from_raw(raw))
            .expect("encode work-status epoch"),
        raw_cbor
    );
    assert_eq!(
        encode_message_to_vec(&MaterializedPromptGeneration::from_inference_generation(
            raw
        ))
        .expect("encode materialized-prompt generation"),
        raw_cbor
    );
}

/// Visible metadata classification covers spoofing-prone default ignorables,
/// variation selectors, tags, and Unicode noncharacters.
#[test]
fn visible_metadata_classifier_covers_default_ignorables_and_noncharacters() {
    for character in [
        '\u{00ad}',
        '\u{034f}',
        '\u{061c}',
        '\u{115f}',
        '\u{180e}',
        '\u{200d}',
        '\u{202e}',
        '\u{2066}',
        '\u{3164}',
        '\u{fe0f}',
        '\u{ffa0}',
        '\u{fff0}',
        '\u{fff8}',
        '\u{1bca0}',
        '\u{1d173}',
        '\u{e0100}',
        '\u{fdd0}',
        '\u{10ffff}',
    ] {
        assert!(
            requires_visible_escape(character),
            "U+{:04X}",
            character as u32
        );
        assert!(visible_escape_metadata(&character.to_string()).starts_with("\\u{"));
    }
    assert!(!requires_visible_escape('🦀'));
}

/// Canonical activation markers must default false for legacy payloads and
/// round-trip true without changing model-visible text.
#[test]
fn canonical_inference_activation_defaults_and_round_trips() {
    let active_submitted = AgentPromptSubmitted {
        internal_content: None,
        delayed: false,
        inference_activation: true,
        agent_id: AgentId::parse("agent-1").expect("agent id"),
        text: "hello".to_owned(),
        trusted_internal_spans: Vec::new(),
        message_class: PromptMessageClass::User,
        internal_kind: None,
        originator: PromptOriginator::User,
        submission_source: PromptSubmissionSource::HumanUi,
        display_name: None,
        ctx_id: None,
    };
    let mut legacy = serde_json::to_value(&active_submitted).expect("encode legacy base");
    legacy
        .as_object_mut()
        .expect("object")
        .remove("inference_activation");
    let decoded: AgentPromptSubmitted =
        serde_json::from_value(legacy).expect("legacy prompt decodes");
    assert!(!decoded.inference_activation);

    let encoded = serde_json::to_value(&active_submitted).expect("encode");
    assert_eq!(encoded["inference_activation"], true);
    assert_eq!(
        serde_json::from_value::<AgentPromptSubmitted>(encoded).expect("decode"),
        active_submitted
    );
    let mut passive_submitted = active_submitted.clone();
    passive_submitted.inference_activation = false;
    let encoded = serde_json::to_value(&passive_submitted).expect("encode false");
    assert!(encoded.get("inference_activation").is_none());
    assert!(
        !serde_json::from_value::<AgentPromptSubmitted>(encoded)
            .expect("decode false")
            .inference_activation
    );

    let active_injected = AgentUserMessageInjected {
        discovery_context: None,
        inference_activation: true,
        agent_id: AgentId::parse("agent-1").expect("agent id"),
        text: "injected".to_owned(),
        message_class: PromptMessageClass::Internal,
    };
    let mut legacy = serde_json::to_value(&active_injected).expect("encode legacy base");
    legacy
        .as_object_mut()
        .expect("object")
        .remove("inference_activation");
    let decoded: AgentUserMessageInjected =
        serde_json::from_value(legacy).expect("legacy injection decodes");
    assert!(!decoded.inference_activation);

    let encoded = serde_json::to_value(&active_injected).expect("encode");
    assert_eq!(encoded["inference_activation"], true);
    assert_eq!(
        serde_json::from_value::<AgentUserMessageInjected>(encoded).expect("decode"),
        active_injected
    );
    let mut passive_injected = active_injected.clone();
    passive_injected.inference_activation = false;
    let encoded = serde_json::to_value(&passive_injected).expect("encode false");
    assert!(encoded.get("inference_activation").is_none());
    assert!(
        !serde_json::from_value::<AgentUserMessageInjected>(encoded)
            .expect("decode false")
            .inference_activation
    );

    let active_steered = AgentPromptSteered {
        internal_content: None,
        delayed: false,
        self_compaction_terminal: None,
        inference_activation: true,
        submission_source: PromptSubmissionSource::HarnessInternal,
        agent_id: AgentId::parse("agent-1").expect("agent id"),
        text: "steered".to_owned(),
        trusted_internal_spans: Vec::new(),
        message_class: PromptMessageClass::User,
        internal_kind: None,
        ctx_id: Some("ctx-1".to_owned()),
    };
    let mut legacy = serde_json::to_value(&active_steered).expect("encode legacy base");
    legacy
        .as_object_mut()
        .expect("object")
        .remove("inference_activation");
    let decoded: AgentPromptSteered =
        serde_json::from_value(legacy).expect("legacy steering decodes");
    assert!(!decoded.inference_activation);

    let encoded = serde_json::to_value(&active_steered).expect("encode");
    assert_eq!(encoded["inference_activation"], true);
    assert_eq!(
        serde_json::from_value::<AgentPromptSteered>(encoded).expect("decode"),
        active_steered
    );
    let mut passive_steered = active_steered.clone();
    passive_steered.inference_activation = false;
    let encoded = serde_json::to_value(&passive_steered).expect("encode false");
    assert!(encoded.get("inference_activation").is_none());
    assert!(
        !serde_json::from_value::<AgentPromptSteered>(encoded)
            .expect("decode false")
            .inference_activation
    );
}

/// Ensures extension-data path wrappers keep the existing string wire shape
/// while giving Rust callers semantic path fields.
#[test]
fn extension_data_paths_use_string_wire_shape() {
    let op = ExtensionDataRequestOp::RenameFile {
        from: ExtensionDataPath::new("old/name"),
        to: ExtensionDataPath::new("new/name"),
    };

    let value = serde_json::to_value(&op).expect("operation should serialize");

    assert_eq!(
        value,
        serde_json::json!({
            "op": "rename_file",
            "from": "old/name",
            "to": "new/name"
        })
    );

    let decoded: ExtensionDataRequestOp =
        serde_json::from_value(value).expect("operation should deserialize");
    assert_eq!(decoded, op);

    let entry = ExtensionDataEntry {
        path: ExtensionDataPath::new("listed/name"),
        is_dir: false,
        len: Some(4),
    };
    let value = serde_json::to_value(&entry).expect("entry should serialize");
    assert_eq!(value["path"], "listed/name");
    let decoded: ExtensionDataEntry =
        serde_json::from_value(value).expect("entry should deserialize");
    assert_eq!(decoded, entry);
}

/// Ensures session targeting extends the request compatibly: old frames decode
/// without the optional field, while an explicit target retains its string
/// shape.
#[test]
fn extension_data_session_target_has_compatible_wire_shape() {
    let legacy = serde_json::json!({
        "request_id": "request-1",
        "scope": "session",
        "op": {
            "op": "read_file",
            "path": "state"
        }
    });
    let decoded: ExtensionDataRequest =
        serde_json::from_value(legacy.clone()).expect("decode legacy request");
    assert!(decoded.expected_session_id.is_none());
    assert_eq!(
        serde_json::to_value(decoded).expect("encode legacy request"),
        legacy
    );

    let expected_session_id = test_session_id("session-1");
    let request = ExtensionDataRequest {
        request_id: "request-2".to_owned(),
        scope: ExtensionDataScope::Session,
        expected_session_id: Some(expected_session_id.clone()),
        op: ExtensionDataRequestOp::ListFiles {
            path: ExtensionDataPath::new(""),
        },
    };
    let encoded = serde_json::to_value(&request).expect("encode targeted request");
    assert_eq!(encoded["expected_session_id"], expected_session_id.as_str());
    assert_eq!(
        serde_json::from_value::<ExtensionDataRequest>(encoded).expect("decode targeted request"),
        request
    );
    assert_eq!(
        serde_json::to_value(ExtensionDataErrorKind::SessionMismatch)
            .expect("encode mismatch kind"),
        "session_mismatch"
    );
}

/// Ensures single-slice decoders reject extra bytes instead of accepting a
/// valid message prefix and ignoring trailing garbage.
#[test]
fn decode_message_from_slice_rejects_trailing_bytes() {
    let message = HarnessInputMessage::Ready(Ready { message: None });
    let mut encoded = encode_harness_input_to_vec(&message).expect("message should encode");
    encoded.extend_from_slice(&[0xff, 0x00]);

    let error = decode_harness_input_from_slice(&encoded).expect_err("trailing bytes should fail");

    assert!(
        error.to_string().contains("trailing bytes"),
        "unexpected error: {error}"
    );
}

/// Ensures framed readers can decode multiple back-to-back protocol messages
/// from one stream.
#[test]
fn multiple_directional_messages_can_share_one_stream() {
    let messages = representative_output_messages();
    let mut writer = HarnessOutputWriter::new(Vec::new());
    for message in &messages {
        writer
            .write_message(message)
            .expect("output message should encode");
    }
    writer.flush().expect("stream should flush");

    let bytes = writer.into_inner();
    let mut reader = HarnessOutputReader::new(path_std_io::Cursor::new(bytes));
    let mut decoded = Vec::new();
    for _ in 0..messages.len() {
        decoded.push(
            reader
                .read_message()
                .expect("read should succeed")
                .expect("message should arrive"),
        );
    }

    assert_eq!(decoded, messages);
}

/// Ensures streaming codec byte accounting reuses the real encode/decode work
/// and attributes each back-to-back item independently.
#[test]
fn directional_message_codec_reports_actual_item_sizes() {
    let messages = representative_output_messages();
    let mut writer = HarnessOutputWriter::new(Vec::new());
    let encoded_sizes = messages
        .iter()
        .map(|message| {
            writer
                .write_message_with_size(message)
                .expect("output message should encode")
        })
        .collect::<Vec<_>>();
    let bytes = writer.into_inner();
    assert_eq!(
        encoded_sizes.iter().map(|bytes| bytes.get()).sum::<u64>(),
        bytes.len() as u64
    );

    let mut reader = HarnessOutputReader::new(path_std_io::Cursor::new(bytes));
    let decoded = messages
        .iter()
        .map(|_| {
            reader
                .read_message_with_size()
                .expect("read should succeed")
                .expect("message should arrive")
        })
        .collect::<Vec<_>>();

    assert_eq!(
        decoded
            .iter()
            .map(|decoded| &decoded.message)
            .collect::<Vec<_>>(),
        messages.iter().collect::<Vec<_>>()
    );
    assert_eq!(
        decoded
            .iter()
            .map(|decoded| decoded.encoded_bytes)
            .collect::<Vec<_>>(),
        encoded_sizes
    );
    assert!(
        reader
            .read_message_with_size()
            .expect("clean EOF should succeed")
            .is_none()
    );
}

/// An interrupted boundary peek cannot discard a message or end the stream.
#[test]
fn streaming_reader_retries_interrupted_boundary_peek() {
    struct InterruptOnce<R> {
        /// Reader to delegate to after the first call.
        inner: R,
        /// Whether to interrupt the next call.
        interrupt: bool,
    }

    impl<R: path_std_io::Read> path_std_io::Read for InterruptOnce<R> {
        fn read(&mut self, buf: &mut [u8]) -> path_std_io::Result<usize> {
            if std::mem::take(&mut self.interrupt) {
                return Err(path_std_io::ErrorKind::Interrupted.into());
            }
            self.inner.read(buf)
        }
    }

    let message = HarnessInputMessage::Ready(Ready { message: None });
    let encoded = encode_harness_input_to_vec(&message).expect("encode message");
    let mut reader = HarnessInputReader::new(InterruptOnce {
        inner: encoded.as_slice(),
        interrupt: true,
    });
    let decoded = reader
        .read_message_with_size()
        .expect("read should recover after interruption")
        .expect("message should arrive");
    assert_eq!(decoded.message, message);
    assert_eq!(decoded.encoded_bytes.get(), encoded.len() as u64);
    assert!(reader.read_message().expect("clean EOF").is_none());
}

/// Ensures a streaming reader accepts EOF only between complete items and
/// rejects incomplete or syntactically invalid CBOR instead of treating either
/// as a clean disconnect.
#[test]
fn streaming_reader_rejects_partial_and_malformed_protocol_items() {
    let message = HarnessInputMessage::Ready(Ready { message: None });
    let mut encoded = encode_harness_input_to_vec(&message).expect("encode message");
    encoded.pop().expect("encoded message is nonempty");

    let partial = HarnessInputReader::new(path_std_io::Cursor::new(encoded))
        .read_message()
        .expect_err("partial item must fail");
    assert!(
        !partial.to_string().is_empty(),
        "partial item must retain its decode error"
    );

    let malformed = HarnessInputReader::new(path_std_io::Cursor::new(vec![0xff]))
        .read_message()
        .expect_err("malformed item must fail");
    assert!(
        !malformed.to_string().is_empty(),
        "malformed item must retain its decode error"
    );
}

/// Ensures extension-defined events cannot spoof first-party event categories
/// that routing and policy code treat as typed protocol events.
#[test]
fn custom_event_rejects_reserved_event_names() {
    let value = serde_json::json!({
        "event": "extension.event",
        "payload": {
            "name": "harness.notice",
            "payload": "spoofed"
        }
    });

    let error = serde_json::from_value::<Event>(value).expect_err("reserved name should fail");

    assert!(
        error.to_string().contains("extension-owned category"),
        "unexpected error: {error}"
    );
}

/// Ensures custom event validation treats manually constructed `Other` values
/// with reserved wire text as reserved categories.
#[test]
fn custom_event_rejects_reserved_category_spelled_as_other() {
    let name = EventName::new(
        EventCategory::Other("harness".to_owned()),
        "info".to_owned(),
    );

    assert!(!CustomEvent::name_is_allowed(&name));

    let error = CustomEvent::try_new(name.clone(), None, CborValue::Null)
        .expect_err("reserved custom event name should fail");
    assert_eq!(error.name(), &name);
    assert_eq!(error.into_name(), name);
}
/// Ensures the panicking EventName constructor enforces dynamic segment
/// validation for public callers.
#[test]
#[should_panic(expected = "invalid event name segment")]
fn event_name_new_panics_on_invalid_segments() {
    let _ = EventName::new(EventCategory::Other("demo.extra".to_owned()), "progress");
}

/// Ensures dynamic event-name construction rejects invalid segment text before
/// custom events can enter routing or serialization.
#[test]
fn custom_event_rejects_direct_empty_segments() {
    assert!(EventName::try_new(EventCategory::Other(String::new()), "progress").is_none());
    assert!(EventName::try_new(EventCategory::Other("demo".to_owned()), String::new()).is_none());
    assert!(
        EventName::try_new(
            EventCategory::Other("harness.notice".to_owned()),
            "progress"
        )
        .is_none()
    );
    assert!(
        EventName::try_new(EventCategory::Other("demo".to_owned()), "extra.progress").is_none()
    );
}

/// Ensures extension-owned custom event categories still round-trip and route
/// by their payload name.
#[test]
fn custom_event_allows_extension_owned_event_names() {
    let event = Event::ExtensionEvent(
        CustomEvent::try_new(
            "demo.progress".parse().expect("custom event name"),
            None,
            CborValue::Text("working".to_owned()),
        )
        .expect("valid custom event"),
    );

    let encoded = serde_json::to_value(&event).expect("serialize custom event");
    let decoded: Event = serde_json::from_value(encoded).expect("decode custom event");

    assert_eq!(decoded.name(), "demo.progress".parse().expect("event name"));
    assert_eq!(decoded, event);
}

/// Optional privacy scope survives encoding, while legacy custom events retain
/// their unscoped meaning rather than acquiring transcript authority.
#[test]
fn custom_event_agent_privacy_scope_roundtrips() {
    let legacy = CustomEvent::try_new("demo.opaque".parse().expect("name"), None, CborValue::Null)
        .expect("custom");
    assert_eq!(legacy.agent_id(), None);
    let scoped = legacy.with_agent_id(AgentId::parse("privacy-agent").expect("agent"));
    let json = serde_json::to_string(&scoped).expect("serialize");
    let decoded: CustomEvent = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(decoded, scoped);
    let legacy: CustomEvent =
        serde_json::from_str(r#"{"name":"demo.opaque","payload":null}"#).expect("legacy");
    assert_eq!(legacy.agent_id(), None);
}

/// Ensures peer-to-harness emits and harness-to-peer deliveries keep distinct
/// wire tags.
#[test]
fn input_emit_and_output_deliver_are_distinct_wire_messages() {
    let event = sample_session_started();
    let input = HarnessInputMessage::emit_with_persist(event.clone(), false);
    let output =
        HarnessOutputMessage::deliver_live(UnixMicros::new(1_700_000_000_000_000), event.clone());

    let input_json = serde_json::to_value(&input).expect("serialize input");
    assert_eq!(input_json["message"], "emit");
    assert_eq!(input_json["payload"]["event"]["event"], "session.started");
    assert_eq!(input_json["payload"]["persist"], false);
    assert!(input_json["payload"].get("transient").is_none());

    let output_json = serde_json::to_value(&output).expect("serialize output");
    assert_eq!(output_json["message"], "deliver");
    assert_eq!(output_json["payload"]["event"]["event"], "session.started");
    assert_eq!(
        output_json["payload"]["recorded_at"],
        serde_json::json!(1_700_000_000_000_000_u64)
    );
    // Live deliveries omit the replay marker entirely; only replayed
    // history pays for the extra field on the wire.
    assert!(output_json["payload"].get("replay").is_none());
    assert!(output_json["payload"].get("seq").is_none());
    assert!(output_json["payload"].get("persist").is_none());
    assert!(output_json["payload"].get("transient").is_none());

    let input_bytes = encode_harness_input_to_vec(&input).expect("encode input");
    assert!(decode_harness_output_from_slice(&input_bytes).is_err());

    let output_bytes = encode_harness_output_to_vec(&output).expect("encode output");
    assert!(decode_harness_input_from_slice(&output_bytes).is_err());
}

/// Both persistence polarities are explicit on the new wire schema, and an
/// envelope containing only the removed `transient` field cannot decode.
#[test]
fn emit_wire_requires_explicit_positive_persistence_metadata() {
    let durable = HarnessInputMessage::emit(sample_session_started());
    let live_only = HarnessInputMessage::emit_transient(sample_session_started());

    for (message, expected) in [(durable, true), (live_only, false)] {
        let json = serde_json::to_value(&message).expect("serialize emit");
        assert_eq!(json["payload"]["persist"], expected);
        assert!(json["payload"].get("transient").is_none());
        assert_eq!(
            serde_json::from_value::<HarnessInputMessage>(json).expect("decode emit"),
            message
        );
    }

    let removed_schema = serde_json::json!({
        "message": "emit",
        "payload": {
            "event": serde_json::to_value(sample_session_started()).expect("serialize event"),
            "transient": false
        }
    });
    assert!(
        serde_json::from_value::<HarnessInputMessage>(removed_schema).is_err(),
        "the removed field must not supply the required positive persistence bit"
    );
}

/// Interception carries both explicit persistence polarities and cannot decode
/// an envelope that supplies only the removed negative field.
#[test]
fn intercept_request_wire_requires_explicit_positive_persistence_metadata() {
    for persist in [true, false] {
        let message = HarnessOutputMessage::InterceptRequest(InterceptRequest {
            event: Box::new(sample_session_started()),
            persist,
        });
        let json = serde_json::to_value(&message).expect("serialize intercept request");
        assert_eq!(json["payload"]["persist"], persist);
        assert!(json["payload"].get("transient").is_none());
        assert_eq!(
            serde_json::from_value::<HarnessOutputMessage>(json).expect("decode intercept request"),
            message
        );
    }

    let removed_schema = serde_json::json!({
        "message": "intercept_request",
        "payload": {
            "event": serde_json::to_value(sample_session_started()).expect("serialize event"),
            "transient": false
        }
    });
    assert!(
        serde_json::from_value::<HarnessOutputMessage>(removed_schema).is_err(),
        "the removed field must not supply required interceptor persistence metadata"
    );
}

/// Routine extension notices use a flat dedicated request with no peer-owned
/// event metadata.
#[test]
fn extension_notice_request_uses_dedicated_input_message() {
    let input = HarnessInputMessage::ExtensionNoticeRequest(ExtensionNoticeRequest {
        message: "bridge reconnecting".to_owned(),
        level: NoticeLevel::Warning,
    });
    let json = serde_json::to_value(&input).expect("serialize input");
    assert_eq!(
        json,
        serde_json::json!({
            "message": "extension_notice_request",
            "payload": {
                "message": "bridge reconnecting",
                "level": "warning"
            }
        })
    );

    let bytes = encode_harness_input_to_vec(&input).expect("encode input");
    assert_eq!(
        decode_harness_input_from_slice(&bytes).expect("decode input"),
        input
    );
    assert!(decode_harness_output_from_slice(&bytes).is_err());
    assert!(decode_message_from_slice::<Event>(&bytes).is_err());
}

/// UI debug stats use a flat dedicated input message and cannot decode as an
/// event or harness output.
#[test]
fn ui_debug_event_stats_request_uses_dedicated_input_message() {
    let input = HarnessInputMessage::UiDebugEventStatsRequest(UiDebugEventStatsRequest {
        extension_name: Some(test_extension_name("std-shell")),
    });
    let json = serde_json::to_value(&input).expect("serialize input");
    assert_eq!(json["message"], "ui_debug_event_stats_request");
    assert_eq!(json["payload"]["extension_name"], "std-shell");

    let bytes = encode_harness_input_to_vec(&input).expect("encode input");
    assert_eq!(
        decode_harness_input_from_slice(&bytes).expect("decode input"),
        input
    );
    assert!(decode_harness_output_from_slice(&bytes).is_err());
    assert!(decode_message_from_slice::<Event>(&bytes).is_err());
}

/// UI shutdown uses a flat dedicated input message and cannot decode as an
/// event or harness output.
#[test]
fn ui_shutdown_request_uses_dedicated_input_message() {
    let input = HarnessInputMessage::UiShutdownRequest(UiShutdownRequest {});
    let json = serde_json::to_value(&input).expect("serialize input");
    assert_eq!(json["message"], "ui_shutdown_request");
    assert_eq!(json["payload"], serde_json::json!({}));

    let bytes = encode_harness_input_to_vec(&input).expect("encode input");
    assert_eq!(
        decode_harness_input_from_slice(&bytes).expect("decode input"),
        input
    );
    assert!(decode_harness_output_from_slice(&bytes).is_err());
    assert!(decode_message_from_slice::<Event>(&bytes).is_err());
}

/// Quit controls and current presentation projections stay directed rather than
/// becoming semantic events; execution and help retain distinct authority.
#[test]
fn ui_quit_control_roundtrips_without_event_authority() {
    for detach in [false, true] {
        let input = HarnessInputMessage::UiQuitRequest(UiQuitRequest {
            request_id: "quit-1".to_owned(),
            detach,
        });
        let json = serde_json::to_value(&input).expect("serialize quit");
        assert_eq!(json["message"], "ui_quit_request");
        assert_eq!(json["payload"]["detach"], detach);
        let bytes = encode_harness_input_to_vec(&input).expect("encode quit");
        assert_eq!(
            decode_harness_input_from_slice(&bytes).expect("decode quit"),
            input
        );
        assert!(decode_message_from_slice::<Event>(&bytes).is_err());
    }
    for disposition in [UiQuitDisposition::Detached, UiQuitDisposition::Terminating] {
        let projection = HarnessOutputMessage::UiQuitDispositionChanged(UiQuitDispositionChanged {
            disposition,
        });
        let projection_json = serde_json::to_value(&projection).expect("serialize projection");
        assert_eq!(projection_json["message"], "ui_quit_disposition_changed");
        let bytes = encode_harness_output_to_vec(&projection).expect("encode projection");
        assert_eq!(
            decode_harness_output_from_slice(&bytes).expect("decode projection"),
            projection
        );
        assert!(decode_message_from_slice::<Event>(&bytes).is_err());

        let output = HarnessOutputMessage::UiQuitResult(UiQuitResult {
            request_id: "quit-1".to_owned(),
            disposition,
        });
        let bytes = encode_harness_output_to_vec(&output).expect("encode result");
        assert_eq!(
            decode_harness_output_from_slice(&bytes).expect("decode result"),
            output
        );
        assert!(decode_message_from_slice::<Event>(&bytes).is_err());
    }
}

/// UI tree inspection uses a flat dedicated input message and cannot decode as
/// an event or harness output.
#[test]
fn ui_tree_request_uses_dedicated_input_message() {
    let input = HarnessInputMessage::UiTreeRequest(UiTreeRequest {
        session_id: test_session_id("s1"),
        target_agent_id: Some(agent_id("agent-1")),
    });
    let json = serde_json::to_value(&input).expect("serialize input");
    assert_eq!(
        json,
        serde_json::json!({
            "message": "ui_tree_request",
            "payload": {
                "session_id": "s1",
                "target_agent_id": "agent-1"
            }
        })
    );
    assert_eq!(
        serde_json::to_value(HarnessInputMessage::UiTreeRequest(UiTreeRequest {
            session_id: test_session_id("s1"),
            target_agent_id: None,
        }))
        .expect("serialize request without target"),
        serde_json::json!({
            "message": "ui_tree_request",
            "payload": {
                "session_id": "s1"
            }
        })
    );

    let bytes = encode_harness_input_to_vec(&input).expect("encode input");
    assert_eq!(
        decode_harness_input_from_slice(&bytes).expect("decode input"),
        input
    );
    assert!(decode_harness_output_from_slice(&bytes).is_err());
    assert!(decode_message_from_slice::<Event>(&bytes).is_err());
}

/// Ensures raw events are not accepted where directional protocol messages are
/// required.
#[test]
fn bare_event_is_not_a_protocol_item_in_either_direction() {
    let bytes = encode_message_to_vec(&sample_session_started()).expect("encode bare event");
    assert!(decode_harness_input_from_slice(&bytes).is_err());
    assert!(decode_harness_output_from_slice(&bytes).is_err());
}

/// Ensures configuration requires stable publisher provenance while retaining
/// the independently optional extension state directory.
#[test]
fn configure_requires_instance_name_and_keeps_state_dir_optional() {
    assert!(
        serde_json::from_value::<Configure>(serde_json::json!({
            "config": null
        }))
        .is_err()
    );
    let parsed: Configure = serde_json::from_value(serde_json::json!({
        "config": null,
        "instance_name": "demo"
    }))
    .expect("configure decodes");

    assert_eq!(parsed.config, CborValue::Null);
    assert_eq!(parsed.instance_name.as_str(), "demo");
    assert_eq!(parsed.state_dir, None);
    assert_eq!(parsed.harness_protocol_version, None);
    assert!(parsed.secrets.is_empty());
    assert!(parsed.absent_optional_secrets.is_empty());

    let with_state = Configure {
        purpose: crate::ConfigurePurpose::Runtime,
        blob_limits: Default::default(),
        harness_protocol_version: Some(crate::PROTOCOL_VERSION),
        instance_name: crate::ExtensionName::parse("test-extension")
            .expect("test extension name must satisfy the identifier grammar"),
        tool_prefix: None,
        config: CborValue::Null,
        state_dir: Some(path_std_path::PathBuf::from("/tmp/tau/state/ext/demo")),
        secrets: path_std_collections::BTreeMap::new(),
        absent_optional_secrets: Default::default(),
        settings_files: Default::default(),
    };
    let json = serde_json::to_value(&with_state).expect("serialize configure");
    assert_eq!(
        json["state_dir"],
        serde_json::json!("/tmp/tau/state/ext/demo")
    );
    assert_eq!(
        json["harness_protocol_version"],
        serde_json::to_value(PROTOCOL_VERSION).expect("protocol version")
    );
    let decoded: Configure = serde_json::from_value(json).expect("decode configure");
    assert_eq!(decoded, with_state);

    let without_state = serde_json::to_value(Configure {
        purpose: crate::ConfigurePurpose::Runtime,
        blob_limits: Default::default(),
        harness_protocol_version: None,
        instance_name: crate::ExtensionName::parse("test-extension")
            .expect("test extension name must satisfy the identifier grammar"),
        tool_prefix: None,
        config: CborValue::Null,
        state_dir: None,
        secrets: path_std_collections::BTreeMap::new(),
        absent_optional_secrets: Default::default(),
        settings_files: Default::default(),
    })
    .expect("serialize configure without state dir");
    assert!(without_state.get("state_dir").is_none());
    assert!(without_state.get("harness_protocol_version").is_none());
    assert!(without_state.get("absent_optional_secrets").is_none());
}

/// Old Configure decoders ignore the optional advertised harness revision,
/// while new decoders accept an old Configure without that field.
#[test]
fn configure_protocol_revision_advertisement_is_additive() {
    #[derive(serde::Deserialize)]
    struct OldConfigure {
        /// Required original config field.
        config: CborValue,
        /// Required original instance identity.
        instance_name: crate::ExtensionName,
    }

    let legacy = serde_json::json!({"config": null, "instance_name": "std-utils"});
    let decoded: Configure = serde_json::from_value(legacy.clone()).expect("old configure");
    assert_eq!(decoded.harness_protocol_version, None);
    let mut newer = legacy;
    newer["harness_protocol_version"] =
        serde_json::to_value(crate::PROTOCOL_VERSION).expect("version");
    newer["absent_optional_secrets"] = serde_json::json!(["optional_key"]);
    let old: OldConfigure = serde_json::from_value(newer.clone()).expect("old decoder");
    assert_eq!(old.instance_name.as_str(), "std-utils");
    assert_eq!(old.config, CborValue::Null);
    let decoded: Configure = serde_json::from_value(newer).expect("new decoder");
    assert_eq!(
        decoded.absent_optional_secrets,
        ["optional_key".to_owned()].into()
    );
    assert_eq!(
        decoded.harness_protocol_version,
        Some(crate::PROTOCOL_VERSION)
    );
}

/// Ensures configure secrets round-trip while Debug output redacts secret
/// material.
#[test]
fn configure_secrets_round_trip_and_debug_redacts_values() {
    // Secret values travel only to explicitly configured extensions and must
    // not leak through derived protocol debug output.
    let mut secrets = path_std_collections::BTreeMap::new();
    secrets.insert("mail_password".to_owned(), SecretValue::new("super-secret"));
    let configure = Configure {
        purpose: crate::ConfigurePurpose::Runtime,
        blob_limits: Default::default(),
        harness_protocol_version: None,
        instance_name: crate::ExtensionName::parse("test-extension")
            .expect("test extension name must satisfy the identifier grammar"),
        tool_prefix: None,
        config: CborValue::Null,
        state_dir: None,
        secrets,
        absent_optional_secrets: Default::default(),
        settings_files: Default::default(),
    };

    let debug = format!("{configure:?}");
    assert!(debug.contains("<redacted>"));
    assert!(!debug.contains("super-secret"));

    let json = serde_json::to_value(&configure).expect("serialize configure");
    assert_eq!(
        json["secrets"]["mail_password"],
        serde_json::json!("super-secret")
    );
    let decoded: Configure = serde_json::from_value(json).expect("decode configure");
    assert_eq!(
        decoded.secrets["mail_password"].expose_secret(),
        "super-secret"
    );
}

/// Ensures directional protocol messages use the expected flat tagged wire
/// representation.
#[test]
fn directional_message_wire_form_uses_flat_message_tag() {
    let input = HarnessInputMessage::Hello(Hello {
        declaration_inspection: false,
        build_identity: None,
        protocol_version: PROTOCOL_VERSION,
        client_name: test_extension_name("provider"),
        client_kind: ClientKind::Provider,
        expected_session_id: None,
        capabilities: Default::default(),
    });
    let input_json = serde_json::to_value(&input).expect("serialize input");
    assert_eq!(input_json["message"], "hello");
    assert!(input_json.get("payload").is_some());
    assert_eq!(
        input_json["payload"]["protocol_version"],
        serde_json::to_value(PROTOCOL_VERSION).expect("protocol version")
    );

    let output = HarnessOutputMessage::Disconnect(Disconnect {
        reason: Some("shutdown".to_owned()),
    });
    let output_json = serde_json::to_value(&output).expect("serialize output");
    assert_eq!(output_json["message"], "disconnect");
    assert!(output_json.get("payload").is_some());
}

/// Hello requires the explicit object-shaped protocol revision and rejects
/// missing, malformed, and legacy scalar values without compatibility defaults.
#[test]
fn hello_protocol_version_wire_shape_fails_closed() {
    let hello = serde_json::json!({
        "client_name": "provider",
        "client_kind": "provider"
    });
    for invalid_version in [
        None,
        Some(serde_json::json!(0)),
        Some(serde_json::json!({"major": 1})),
        Some(serde_json::json!({"major": "1", "minor": 0})),
    ] {
        let mut candidate = hello.clone();
        if let Some(version) = invalid_version {
            candidate["protocol_version"] = version;
        }
        assert!(
            serde_json::from_value::<Hello>(candidate.clone()).is_err(),
            "accepted invalid protocol version: {candidate}"
        );
        let mut cbor = Vec::new();
        ciborium::into_writer(&candidate, &mut cbor).expect("encode malformed Hello");
        assert!(
            ciborium::from_reader::<Hello, _>(cbor.as_slice()).is_err(),
            "accepted invalid CBOR protocol version: {candidate}"
        );
    }
}

/// UI session admission fields retain their exact optional Hello shape and
/// acknowledgement tag across JSON wire round trips.
#[test]
fn ui_session_admission_wire_round_trip() {
    let expected = SessionId::parse("session-1").expect("valid session id");
    let hello = HarnessInputMessage::Hello(Hello {
        declaration_inspection: false,
        build_identity: None,
        protocol_version: PROTOCOL_VERSION,
        client_name: test_extension_name("ui"),
        client_kind: ClientKind::Ui,
        expected_session_id: Some(expected.clone()),
        capabilities: Vec::new(),
    });
    let hello_json = serde_json::to_value(&hello).expect("serialize hello");
    assert_eq!(
        hello_json["payload"]["expected_session_id"],
        serde_json::json!("session-1")
    );
    assert_eq!(
        serde_json::from_value::<HarnessInputMessage>(hello_json).expect("decode hello"),
        hello
    );

    let absent = serde_json::json!({
        "message": "hello",
        "payload": {
            "protocol_version": PROTOCOL_VERSION,
            "client_name": "ui",
            "client_kind": "ui"
        }
    });
    let HarnessInputMessage::Hello(absent) =
        serde_json::from_value(absent).expect("decode legacy absent field")
    else {
        panic!("expected hello");
    };
    assert!(absent.expected_session_id.is_none());

    let accepted = HarnessOutputMessage::SessionAccepted(SessionAccepted {
        session_id: expected,
        harness_protocol_version: Some(PROTOCOL_VERSION),
    });
    let accepted_json = serde_json::to_value(&accepted).expect("serialize acknowledgement");
    assert_eq!(accepted_json["message"], "session_accepted");
    assert_eq!(
        accepted_json["payload"]["session_id"],
        serde_json::json!("session-1")
    );
    assert_eq!(
        accepted_json["payload"]["harness_protocol_version"],
        serde_json::to_value(PROTOCOL_VERSION).expect("protocol version")
    );
    assert_eq!(
        serde_json::from_value::<HarnessOutputMessage>(accepted_json)
            .expect("decode acknowledgement"),
        accepted
    );
}

/// Protocol 4.1 UIs must decode the protocol 4.0 acknowledgement shape as an
/// unsupported optional feature rather than failing admission.
#[test]
fn session_accepted_defaults_absent_harness_protocol_version() {
    let old = serde_json::json!({
        "message": "session_accepted",
        "payload": {"session_id": "session-1"}
    });
    let HarnessOutputMessage::SessionAccepted(accepted) =
        serde_json::from_value(old).expect("decode 4.0 acknowledgement")
    else {
        panic!("expected session acknowledgement");
    };
    assert_eq!(accepted.session_id, test_session_id("session-1"));
    assert_eq!(accepted.harness_protocol_version, None);
}

/// A protocol 4.0-style UI decoder that knows only `session_id` must ignore
/// the additive 4.1 acknowledgement field and continue admission.
#[test]
fn old_ui_shape_ignores_session_accepted_harness_protocol_version() {
    #[derive(serde::Deserialize)]
    struct OldSessionAccepted {
        session_id: SessionId,
    }

    let payload = serde_json::json!({
        "session_id": "session-1",
        "harness_protocol_version": {"major": 4, "minor": 1}
    });
    let accepted: OldSessionAccepted =
        serde_json::from_value(payload).expect("old UI shape ignores additive field");
    assert_eq!(accepted.session_id, test_session_id("session-1"));
}

/// Exhausted-extension recovery remains a flat directed input with an optional
/// configured name and cannot be confused with a generic event.
#[test]
fn ui_retry_extension_request_uses_dedicated_input_message() {
    for (extension_name, expected_payload) in [
        (
            Some(ExtensionName::parse("tool-a").expect("valid extension name")),
            serde_json::json!({"extension_name": "tool-a"}),
        ),
        (None, serde_json::json!({})),
    ] {
        let input = HarnessInputMessage::UiRetryExtensionRequest(UiRetryExtensionRequest {
            restart_running: false,
            extension_name,
        });
        assert_eq!(
            serde_json::to_value(&input).expect("serialize request"),
            serde_json::json!({
                "message": "ui_retry_extension_request",
                "payload": expected_payload,
            })
        );
        let bytes = encode_harness_input_to_vec(&input).expect("encode request");
        assert_eq!(
            decode_harness_input_from_slice(&bytes).expect("decode request"),
            input
        );
        assert!(decode_harness_output_from_slice(&bytes).is_err());
        assert!(decode_message_from_slice::<Event>(&bytes).is_err());
    }
}

/// Ensures events serialize with dotted event names as the wire tag.
#[test]
fn event_wire_form_uses_dotted_event_tag() {
    let event = Event::ToolStarted(ToolStarted {
        model_visible_name: None,
        parent_call_id: None,
        invocation_policy: ToolInvocationPolicy::default(),
        call_id: "call-1".into(),
        tool_name: ToolName::new("echo"),
        arguments: CborValue::Text("hi".to_owned()),
        agent_id: agent_id("agent-1"),
        originator: PromptOriginator::User,
    });
    let json = serde_json::to_value(&event).expect("serialize");
    assert_eq!(json["event"], "tool.started");
    assert!(json.get("payload").is_some());
}

/// Internal extension prompt requests are a narrow control request, not a
/// durable transcript fact. This locks in the current wire name and field set.
#[test]
fn extension_internal_prompt_submit_request_wire_form() {
    let event = Event::ExtInternalPromptSubmitRequest(ExtInternalPromptSubmitRequest {
        delivery_delay: None,
        agent_id: agent_id("agent-1"),
        content: InternalPromptContent::Notice(ContextNotice::builder("timer fired")),
        ctx_id: Some("timer:wake:1".to_owned()),
        activation_kind: None,
    });
    let json = serde_json::to_value(&event).expect("serialize");
    assert_eq!(json["event"], "extension.internal_prompt_submit_request");
    assert_eq!(json["payload"]["agent_id"], "agent-1");
    assert_eq!(json["payload"]["ctx_id"], "timer:wake:1");
    assert!(json["payload"].get("message_class").is_none());
    assert_eq!(
        event.name(),
        EventName::EXTENSION_INTERNAL_PROMPT_SUBMIT_REQUEST
    );
}

/// Obsolete dotted requests must not regain event decoders: UI requests now use
/// directional inputs, and the removed extension user-message request has no
/// protocol path.
#[test]
fn removed_dotted_request_events_have_no_decoder() {
    for (tag, removed) in [
        (
            "ui.detach_request",
            serde_json::json!({
                "event": "ui.detach_request",
                "payload": {}
            }),
        ),
        (
            "ui.tree_request",
            serde_json::json!({
                "event": "ui.tree_request",
                "payload": {
                    "session_id": "s1",
                    "target_agent_id": "agent-1"
                }
            }),
        ),
        (
            "extension.prompt_submit_request",
            serde_json::json!({
                "event": "extension.prompt_submit_request",
                "payload": {
                    "agent_id": "agent-1",
                    "text": "removed user message",
                    "message_class": "user"
                }
            }),
        ),
    ] {
        assert!(
            serde_json::from_value::<Event>(removed).is_err(),
            "{tag} unexpectedly decoded as Event"
        );
    }
}

/// Removed fixed-session control encodings must fail at the directional input
/// decoder instead of being treated as an unknown but actionable request.
#[test]
fn removed_session_switch_and_detach_input_encodings_have_no_decoder() {
    let old_detach = serde_json::json!({
        "message": "ui_detach_request",
        "payload": {}
    });
    let mut old_switch = serde_json::to_value(HarnessInputMessage::emit(Event::SessionStarted(
        SessionStarted {
            session_id: SessionId::parse("s1").expect("session id"),
            reason: SessionStartReason::Initial,
        },
    )))
    .expect("serialize input envelope");
    old_switch["payload"]["event"] = serde_json::json!({
        "event": "ui.switch_session",
        "payload": {
            "new_session_id": "s2",
            "reason": "new"
        }
    });

    for removed in [old_detach, old_switch] {
        let bytes = encode_message_to_vec(&removed).expect("encode removed wire value");
        assert!(decode_message_from_slice::<HarnessInputMessage>(&bytes).is_err());
    }
}

/// Ensures model ids split only on the first slash so provider model names may
/// contain slashes.
#[test]
fn model_id_parses_provider_and_slashy_model_name() {
    // OpenRouter and similar providers use native model ids such as
    // `anthropic/claude-sonnet-4`. The first slash separates Tau's provider
    // namespace; remaining slashes belong to the provider-native model id.
    let model: ModelId = "openrouter/anthropic/claude-sonnet-4"
        .parse()
        .expect("model id");

    assert_eq!(model.provider.as_str(), "openrouter");
    assert_eq!(model.model.as_str(), "anthropic/claude-sonnet-4");
    assert_eq!(model.to_string(), "openrouter/anthropic/claude-sonnet-4");
}

/// Ensures provider model declaration and canonical state use distinct provider
/// event names.
#[test]
fn provider_model_event_names_match_wire_family() {
    // Both names are routed and intercepted independently. Keep the
    // peer-authored declaration distinct from the harness-authored
    // current-state projection.
    let cases = [
        (
            Event::ProviderModelsDeclared(ProviderModelsDeclared { models: Vec::new() }),
            "provider.models_declared",
        ),
        (
            Event::ProviderModelsUpdated(ProviderModelsUpdated {
                publisher_extension_id: crate::ExtensionName::parse("provider")
                    .expect("test extension name must satisfy the identifier grammar"),
                models: Vec::new(),
            }),
            "provider.models_updated",
        ),
    ];

    for (event, expected) in cases {
        assert_eq!(event.name().to_string(), expected);
        let json = serde_json::to_value(&event).expect("serialize");
        assert_eq!(json["event"], expected);
        assert!(!event.defaults_to_persist());
        let mut cbor = Vec::new();
        ciborium::into_writer(&event, &mut cbor).expect("encode cbor");
        assert_eq!(
            ciborium::from_reader::<Event, _>(cbor.as_slice()).expect("decode cbor"),
            event
        );
    }
}

/// Tool declarations and canonical state retain distinct wire names, transient
/// defaults, and canonical configured-instance provenance.
#[test]
fn tool_lifecycle_event_names_and_provenance_match_wire_family() {
    let declaration = ToolRegistrationDeclared {
        tool: echo_tool_spec(),
        tool_group: None,
        prompt_fragment: None,
    };
    let cases = [
        (
            Event::ToolRegistrationDeclared(declaration.clone()),
            "tool.registration_declared",
        ),
        (
            Event::ToolUnregistrationDeclared(ToolUnregistrationDeclared {
                tool_name: ToolName::new("echo"),
            }),
            "tool.unregistration_declared",
        ),
        (
            Event::ToolRegister(ToolRegister {
                publisher_extension_id: crate::ExtensionName::parse("tool-extension")
                    .expect("test extension name must satisfy the identifier grammar"),
                publisher_instance_id: ExtensionInstanceId::new(9),
                tool: declaration.tool,
                tool_group: None,
                prompt_fragment: None,
            }),
            "tool.register",
        ),
        (
            Event::ToolUnregister(ToolUnregister {
                publisher_extension_id: crate::ExtensionName::parse("tool-extension")
                    .expect("test extension name must satisfy the identifier grammar"),
                publisher_instance_id: ExtensionInstanceId::new(9),
                tool_name: ToolName::new("echo"),
            }),
            "tool.unregister",
        ),
    ];

    for (event, expected) in cases {
        assert_eq!(event.name().to_string(), expected);
        let json = serde_json::to_value(&event).expect("serialize");
        assert_eq!(json["event"], expected);
        assert!(!event.defaults_to_persist());
        let mut cbor = Vec::new();
        ciborium::into_writer(&event, &mut cbor).expect("encode cbor");
        assert_eq!(
            ciborium::from_reader::<Event, _>(cbor.as_slice()).expect("decode cbor"),
            event
        );
    }
}

/// Tool progress submission and canonical observation share a payload while
/// retaining distinct transient wire names.
#[test]
fn tool_progress_report_and_canonical_fact_have_distinct_wire_names() {
    let progress = ToolProgress {
        call_id: "progress-call".into(),
        tool_name: ToolName::new("owned_tool"),
        message: Some("running".to_owned()),
        progress: Some(ProgressUpdate {
            current: Some(1),
            total: Some(2),
        }),
        display: None,
    };
    for (event, expected) in [
        (
            Event::ToolProgressReported(progress.clone()),
            "tool.progress_reported",
        ),
        (Event::ToolProgress(progress.clone()), "tool.progress"),
    ] {
        assert_eq!(event.name().to_string(), expected);
        assert!(!event.defaults_to_persist());
        let json = serde_json::to_value(&event).expect("serialize progress event");
        assert_eq!(json["event"], expected);
        assert_eq!(
            serde_json::from_value::<Event>(json).expect("decode progress event"),
            event
        );
    }
}

/// Terminal tool reports and canonical facts retain distinct wire names while
/// reusing the exact payload DTOs.
#[test]
fn terminal_tool_reports_and_canonical_facts_have_distinct_wire_names() {
    let result = ToolResult {
        captured_output: None,
        presentation: Default::default(),
        call_id: "result-call".into(),
        tool_name: ToolName::new("owned_tool"),
        tool_type: ToolType::Function,
        result: CborValue::Text("ok".to_owned()),
        provider_content: Vec::new(),
        kind: ToolResultKind::Final,
        display: None,
        originator: PromptOriginator::User,
    };
    let error = ToolError {
        captured_output: None,
        presentation: Default::default(),
        call_id: "error-call".into(),
        tool_name: ToolName::new("owned_tool"),
        tool_type: ToolType::Function,
        message: "failed".to_owned(),
        details: None,
        display: None,
        originator: PromptOriginator::User,
    };
    let cancelled = ToolCancelled {
        output: None,
        captured_output: None,
        presentation: Default::default(),
        call_id: "cancelled-call".into(),
        tool_name: ToolName::new("owned_tool"),
        tool_type: ToolType::Function,
        display: Some(ToolUseState {
            args: "query: example".to_owned(),
            info_chips: vec!["✗ Exa → ⊘ Parallel".to_owned()],
            status: ToolUseStatus::Warning,
            status_text: "cancelled".to_owned(),
            ..Default::default()
        }),
    };
    let result_display = ToolResultDisplay::from(&result);
    for (event, expected) in [
        (
            Event::ToolResultReported(result.clone()),
            "tool.result_reported",
        ),
        (Event::ToolResult(result), "tool.result"),
        (
            Event::ToolResultDisplay(result_display),
            "tool.result_display",
        ),
        (
            Event::ToolErrorReported(error.clone()),
            "tool.error_reported",
        ),
        (Event::ToolError(error), "tool.error"),
        (
            Event::ToolCancelledReported(cancelled.clone()),
            "tool.cancelled_reported",
        ),
        (Event::ToolCancelled(cancelled), "tool.cancelled"),
    ] {
        assert_eq!(event.name().to_string(), expected);
        let json = serde_json::to_value(&event).expect("serialize terminal event");
        assert_eq!(json["event"], expected);
        assert_eq!(
            serde_json::from_value::<Event>(json).expect("decode terminal event"),
            event
        );
    }
}

/// Ensures execution lifecycle events retain the provider wire-family event
/// names.
#[test]
fn execution_events_use_provider_wire_family() {
    // Provider extensions own execution status; agent transcript events use
    // `agent.*`, but provider execution progress remains in the `provider.*`
    // family so subscribers can route it separately.
    let cases = [
        (
            Event::ProviderPromptSubmitted(ProviderPromptSubmitted {
                agent_prompt_id: test_agent_prompt_id("sp-1"),
                originator: PromptOriginator::User,
            }),
            "provider.prompt_submitted",
        ),
        (
            Event::ProviderResponseUpdated(ProviderResponseUpdated {
                agent_prompt_id: test_agent_prompt_id("sp-1"),
                agent_id: agent_id("engineer_abcd1234"),
                deltas: Vec::new(),
                compaction: None,
                status: None,
                response_stats: None,
                originator: PromptOriginator::User,
            }),
            "provider.response_updated",
        ),
        (
            Event::ProviderResponseFinished(ProviderResponseFinished {
                dispatch_to_first_semantic_us: None,
                compaction_input_bytes: None,
                error_category: None,
                automatic_compaction_decision: None,
                estimated_api_cost_rates: None,
                estimated_api_cost_increment: None,

                agent_prompt_id: test_agent_prompt_id("sp-1"),
                agent_id: agent_id("engineer_abcd1234"),
                stop_reason: ProviderStopReason::EndTurn,
                error: None,
                failure_kind: None,
                context_limit_telemetry: None,
                interrupted_retry: false,
                accepted_trailer_text: Vec::new(),
                full_tool_call_displays: Vec::new(),
                streamed_tool_items: Vec::new(),
                final_status_disposition: FinalStatusDisposition::Accepted,
                recovery_disposition: ContextRecoveryDisposition::None,
                output_length_disposition: OutputLengthDisposition::None,
                originator: PromptOriginator::User,
                output_items: Vec::new(),
                usage: None,
                compaction_original_input_tokens: None,
                compaction_output_tokens: None,
                backend: None,
                provider_attempt: Default::default(),
                provider_response_id: None,
                ws_pool_delta: None,
            }),
            "provider.response_finished",
        ),
    ];

    for (event, expected) in cases {
        assert_eq!(event.name().to_string(), expected);
        let json = serde_json::to_value(&event).expect("serialize");
        assert_eq!(json["event"], expected);
    }
}

/// Provider peers use distinct transient report wires; only the harness emits
/// canonical execution facts and directed retry outcomes.
#[test]
fn provider_execution_reports_use_distinct_transient_wires() {
    let prompt_id = test_agent_prompt_id("sp-1");
    let agent_id = agent_id("engineer_abcd1234");
    let reports = [
        (
            Event::ProviderPromptSubmittedReported(ProviderPromptSubmitted {
                agent_prompt_id: prompt_id.clone(),
                originator: PromptOriginator::User,
            }),
            EventName::PROVIDER_PROMPT_SUBMITTED_REPORTED,
        ),
        (
            Event::ProviderResponseUpdatedReported(ProviderResponseUpdated {
                agent_prompt_id: prompt_id.clone(),
                agent_id: agent_id.clone(),
                deltas: Vec::new(),
                compaction: None,
                status: None,
                response_stats: None,
                originator: PromptOriginator::User,
            }),
            EventName::PROVIDER_RESPONSE_UPDATED_REPORTED,
        ),
        (
            Event::ProviderResponseFinishedReported(ProviderResponseFinishedReport {
                dispatch_to_first_semantic_us: None,
                compaction_input_bytes: None,
                error_category: None,
                automatic_compaction_decision: None,
                estimated_api_cost_rates: None,
                estimated_api_cost_increment: None,

                agent_prompt_id: prompt_id.clone(),
                agent_id,
                stop_reason: ProviderStopReason::EndTurn,
                error: None,
                failure_kind: None,
                context_limit_telemetry: None,
                recovery_disposition: ContextRecoveryDisposition::None,
                output_length_disposition: OutputLengthDisposition::None,
                originator: PromptOriginator::User,
                output_items: Vec::new(),
                usage: None,
                compaction_original_input_tokens: None,
                compaction_output_tokens: None,
                backend: None,
                provider_attempt: Default::default(),
                provider_response_id: None,
                ws_pool_delta: None,
            }),
            EventName::PROVIDER_RESPONSE_FINISHED_REPORTED,
        ),
        (
            Event::ProviderRetryPromptResultReported(ProviderRetryPromptResult {
                request_id: RetryPromptRequestId::parse("retry-1").expect("retry id"),
                agent_prompt_id: prompt_id.clone(),
                status: RetryPromptStatus::Accepted,
            }),
            EventName::PROVIDER_RETRY_PROMPT_RESULT_REPORTED,
        ),
        (
            Event::ProviderCacheMissDiagnosticReported(ProviderCacheMissDiagnostic {
                agent_prompt_id: prompt_id,
                model: "provider/model".into(),
                originator: PromptOriginator::User,
                tool_choice: ToolChoice::default(),
                ws_pool_delta: None,
                input_tokens: 1,
                cached_tokens: 0,
                previous_input_tokens: 1,
                cacheable_input_tokens: 1,
                corrected_cache_efficiency: 0.0,
            }),
            EventName::PROVIDER_CACHE_MISS_DIAGNOSTIC_REPORTED,
        ),
    ];
    for (event, expected_name) in reports {
        assert_eq!(event.name(), expected_name);
        assert!(!event.defaults_to_persist());
        let json = serde_json::to_value(&event).expect("encode report");
        assert_eq!(json["event"], expected_name.to_string());
        assert_eq!(
            serde_json::from_value::<Event>(json).expect("decode report"),
            event
        );
    }

    let legacy = serde_json::json!({
        "event": "provider.retry_prompt_result",
        "payload": {
            "request_id": "retry-1",
            "agent_prompt_id": "sp-1",
            "status": "accepted"
        }
    });
    assert!(serde_json::from_value::<Event>(legacy).is_err());
}

/// Ensures provider response updates require the new delta-routing fields
/// rather than accepting legacy text/thinking snapshots.
#[test]
fn provider_response_updated_requires_delta_routing_fields() {
    // The provider streaming payload is delta-based. Legacy text/thinking
    // snapshots must fail instead of silently decoding as empty delta updates.
    let value = serde_json::json!({
        "agent_prompt_id": "sp-1",
        "agent_id": "engineer_abcd1234",
        "text": "legacy assistant text",
        "thinking": "legacy reasoning text"
    });

    let error = serde_json::from_value::<ProviderResponseUpdated>(value)
        .expect_err("legacy streaming payload should not decode");
    assert!(
        error.to_string().contains("text"),
        "unexpected error: {error}"
    );
}

/// A provider can terminalize before the first live sample, including with zero
/// elapsed.
#[test]
fn first_semantic_accounting_survives_terminal_conversion_and_absent_writers() {
    let mut report = representative_events()
        .into_iter()
        .find_map(|event| match event {
            Event::ProviderResponseFinished(response) => {
                Some(ProviderResponseFinishedReport::from(response))
            }
            _ => None,
        })
        .expect("canonical fixture");
    for elapsed in [None, Some(0), Some(17000)] {
        report.dispatch_to_first_semantic_us = elapsed;
        let json = serde_json::to_value(&report).expect("report JSON");
        assert_eq!(
            json.get("dispatch_to_first_semantic_us").is_some(),
            elapsed.is_some()
        );
        let decoded: ProviderResponseFinishedReport =
            serde_json::from_value(json).expect("decode report");
        let canonical = decoded.into_canonical(FinalStatusDisposition::Accepted);
        let mut cbor = Vec::new();
        ciborium::into_writer(&canonical, &mut cbor).expect("encode canonical");
        let restored: ProviderResponseFinished =
            ciborium::from_reader(cbor.as_slice()).expect("decode canonical");
        assert_eq!(restored.dispatch_to_first_semantic_us, elapsed);
    }
}

/// Provider response stats preserve zero-valued first-output timing, omit and
/// default its absence, and round-trip provider-owned live observations.
#[test]
fn provider_response_updated_response_stats_round_trip() {
    let update = ProviderResponseUpdated {
        agent_prompt_id: test_agent_prompt_id("sp-1"),
        agent_id: agent_id("engineer_abcd1234"),
        deltas: Vec::new(),
        compaction: None,
        status: None,
        response_stats: Some(ProviderResponseStats {
            current: ProviderResponseStatsSample {
                response_bytes_received: 12_345,
                elapsed_micros: 2_000_000,
            },
            previous: ProviderResponseStatsSample {
                response_bytes_received: 4096,
                elapsed_micros: 1_000_000,
            },
            first_semantic_output_elapsed_micros: Some(0),
        }),
        originator: PromptOriginator::User,
    };

    let value = serde_json::to_value(&update).expect("serialize response stats update");
    assert_eq!(
        value["response_stats"]["current"]["response_bytes_received"],
        12_345
    );
    assert_eq!(
        value["response_stats"]["first_semantic_output_elapsed_micros"],
        0
    );
    let decoded: ProviderResponseUpdated =
        serde_json::from_value(value.clone()).expect("decode response stats update");
    assert_eq!(decoded, update);

    let mut absent = value;
    absent["response_stats"]
        .as_object_mut()
        .expect("response stats object")
        .remove("first_semantic_output_elapsed_micros");
    let decoded_absent: ProviderResponseUpdated =
        serde_json::from_value(absent).expect("decode absent first-output timing");
    assert_eq!(
        decoded_absent
            .response_stats
            .expect("response stats")
            .first_semantic_output_elapsed_micros,
        None
    );
    assert_eq!(
        ProviderResponseStats::default().first_semantic_output_elapsed_micros,
        None
    );
    let absent_value =
        serde_json::to_value(ProviderResponseStats::default()).expect("serialize default stats");
    assert!(
        absent_value
            .get("first_semantic_output_elapsed_micros")
            .is_none()
    );
}

/// Ensures generic watched-agent watch snapshots keep optional change metadata
/// optional while preserving the authoritative full watched set.
#[test]
fn agent_watches_updated_serde_round_trip() {
    let update = AgentWatchesUpdated {
        session_id: test_session_id("session_123"),
        watcher_id: agent_id("engineer_parent"),
        watched_agent_ids: vec![agent_id("engineer_child")],
        changed_agent_id: None,
        cause: AgentWatchUpdateCause::SessionSnapshot,
    };
    let value = serde_json::to_value(Event::AgentWatchesUpdated(update.clone()))
        .expect("serialize watches");
    assert_eq!(value["event"], "agent.watches_updated");
    assert!(value["payload"].get("changed_agent_id").is_none());
    let round_trip = serde_json::from_value::<Event>(value).expect("decode watches");
    assert_eq!(round_trip, Event::AgentWatchesUpdated(update));
}

/// Ensures generic agent stats snapshots preserve work status alongside
/// partial/unknown context usage, runtime state, tool counters, and optional
/// inner-turn evidence.
#[test]
fn agent_stats_updated_serde_round_trip() {
    let update = AgentStatsUpdated {
        session_id: test_session_id("session_123"),
        agent_id: agent_id("engineer_child"),
        work_status: WorkStatusSnapshot::new(
            AgentWorkStatusPhase::Working,
            Some("trace lifecycle".to_owned()),
        )
        .expect("valid status"),
        navigation_mode: AgentNavigationMode::Active,
        runtime_state: AgentRuntimeState::Running,
        turn_activity: AgentTurnActivity::Idle,
        tools: AgentToolStats {
            in_flight: 1,
            started_total: 3,
        },
        context: AgentContextStats {
            input_tokens: Some(42_000),
            cached_tokens: None,
            context_window: Some(200_000),
            percent_used: Some(21),
        },
        inner_turns_total: Some(123),
        queued_context_items: None,
        estimated_api_cost: Default::default(),
        creator_subtree_estimated_api_cost: Default::default(),
    };
    let value =
        serde_json::to_value(Event::AgentStatsUpdated(update.clone())).expect("serialize stats");
    assert_eq!(value["event"], "agent.stats_updated");
    assert!(value["payload"]["context"].get("cached_tokens").is_none());
    assert_eq!(value["payload"]["work_status"]["phase"], "working");
    assert_eq!(value["payload"]["work_status"]["title"], "trace lifecycle");
    assert_eq!(value["payload"]["inner_turns_total"], 123);
    let round_trip = serde_json::from_value::<Event>(value).expect("decode stats");
    assert_eq!(round_trip, Event::AgentStatsUpdated(update));
}

/// Decodes a legacy complete stats snapshot without transient optional fields
/// as unavailable evidence, so a mixed-version peer cannot claim a false zero.
#[test]
fn agent_stats_updated_defaults_missing_creator_subtree_cost() {
    let event = serde_json::json!({
        "event": "agent.stats_updated",
        "payload": {
            "session_id": "session_123",
            "agent_id": "engineer_child",
            "work_status": { "phase": "unreported" },
            "navigation_mode": "active",
            "runtime_state": "idle",
            "turn_activity": "idle",
            "tools": { "in_flight": 0, "started_total": 0 },
            "context": {},
            "estimated_api_cost": 7
        }
    });
    let Event::AgentStatsUpdated(stats) =
        serde_json::from_value(event).expect("legacy stats decode")
    else {
        panic!("expected agent stats");
    };
    assert_eq!(stats.estimated_api_cost.as_picodollars(), 7);
    assert_eq!(stats.creator_subtree_estimated_api_cost.as_picodollars(), 0);
    assert_eq!(stats.inner_turns_total, None);
}

/// Work-status serde accepts every approved phase/title shape and preserves its
/// canonical wire representation.
#[test]
fn work_status_snapshot_serde_accepts_valid_phase_title_shapes() {
    let multibyte_boundary_title = "🦀".repeat(40);
    let cases = [
        ("unreported", AgentWorkStatusPhase::Unreported, None),
        (
            "working",
            AgentWorkStatusPhase::Working,
            Some("inspect logs"),
        ),
        ("done", AgentWorkStatusPhase::Done, Some("ship fix")),
        (
            "blocked",
            AgentWorkStatusPhase::Blocked,
            Some("await approval"),
        ),
        (
            "waiting",
            AgentWorkStatusPhase::Waiting,
            Some("await automation"),
        ),
        ("unknown", AgentWorkStatusPhase::Unknown, None),
        (
            "unknown",
            AgentWorkStatusPhase::Unknown,
            Some("last known task"),
        ),
        (
            "working",
            AgentWorkStatusPhase::Working,
            Some(multibyte_boundary_title.as_str()),
        ),
    ];

    for (wire_phase, phase, title) in cases {
        let wire = serde_json::json!({ "phase": wire_phase, "title": title });
        let decoded = serde_json::from_value::<WorkStatusSnapshot>(wire.clone())
            .expect("valid work-status wire shape");
        assert_eq!(decoded.phase(), phase);
        assert_eq!(decoded.title(), title);
        assert_eq!(
            serde_json::to_value(&decoded).expect("serialize canonical work status"),
            wire
        );
        let notification = AgentWatchWorkStatusNotification {
            session_id: test_session_id("session-1"),
            subscription_id: "watch-1".to_owned(),
            status_epoch: AgentWorkStatusEpoch::from_raw(1),
            work_status: decoded.clone(),
            initial: true,
        };
        let entry = SessionAgentListEntry {
            agent_id: agent_id("agent-1"),
            lifecycle: SessionAgentLifecycle::Live {
                runtime_state: AgentRuntimeState::Idle,
                navigation_mode: AgentNavigationMode::Active,
            },
            persistence: SessionAgentPersistence::Durable,
            facts: SessionAgentFacts::Missing,
            work_status: Some(decoded),
            turn_activity: None,
        };
        let mut encoded = Vec::new();
        ciborium::into_writer(&notification, &mut encoded).expect("encode watch snapshot");
        let restored: AgentWatchWorkStatusNotification =
            ciborium::from_reader(encoded.as_slice()).expect("decode watch snapshot");
        let restored_entry: SessionAgentListEntry =
            serde_json::from_value(serde_json::to_value(entry).expect("serialize listed snapshot"))
                .expect("decode listed snapshot");
        assert_eq!(restored, notification);
        assert_eq!(
            restored_entry.work_status.as_ref(),
            Some(&restored.work_status)
        );
    }
}

/// Work-status serde rejects invalid phase/title shapes and noncanonical
/// titles.
#[test]
fn work_status_snapshot_serde_rejects_invalid_phase_title_shapes() {
    let invalid = [
        serde_json::json!({ "phase": "unreported", "title": "unexpected task" }),
        serde_json::json!({ "phase": "working", "title": null }),
        serde_json::json!({ "phase": "done", "title": null }),
        serde_json::json!({ "phase": "blocked", "title": null }),
        serde_json::json!({ "phase": "waiting", "title": null }),
        serde_json::json!({ "phase": "unknown", "title": "" }),
        serde_json::json!({ "phase": "unknown", "title": " leading space" }),
        serde_json::json!({ "phase": "unknown", "title": "trailing space " }),
        serde_json::json!({ "phase": "unknown", "title": "two\nlines" }),
        serde_json::json!({ "phase": "unknown", "title": "two\u{2028}lines" }),
        serde_json::json!({ "phase": "unknown", "title": "two\u{2029}lines" }),
        serde_json::json!({ "phase": "working", "title": "control\u{7}" }),
        serde_json::json!({ "phase": "working", "title": "🦀".repeat(41) }),
        serde_json::json!({ "phase": "unknown", "title": "x".repeat(161) }),
    ];

    for wire in invalid {
        assert!(
            serde_json::from_value::<WorkStatusSnapshot>(wire).is_err(),
            "invalid wire must fail decoding"
        );
    }
}

/// Ensures the provider repetition stop reason has a stable protocol spelling.
#[test]
fn provider_stop_reason_repetition_detected_uses_snake_case_wire_value() {
    let json = serde_json::to_value(ProviderStopReason::RepetitionDetected)
        .expect("serialize stop reason");
    assert_eq!(json, serde_json::json!("repetition_detected"));
    let decoded: ProviderStopReason =
        serde_json::from_value(json).expect("deserialize stop reason");
    assert_eq!(decoded, ProviderStopReason::RepetitionDetected);
}

/// External peer failures have a closed, actionable wire vocabulary rather than
/// forwarding target-local diagnostics.
#[test]
fn external_agent_message_failures_use_fixed_snake_case_wire_values() {
    for (failure, spelling) in [
        (
            ExternalAgentMessageFailure::TargetSessionChanged,
            "target_session_changed",
        ),
        (
            ExternalAgentMessageFailure::NoInterSessionReceiver,
            "no_inter_session_receiver",
        ),
        (
            ExternalAgentMessageFailure::RecipientStopped,
            "recipient_stopped",
        ),
        (
            ExternalAgentMessageFailure::RecipientRestoredUnavailable,
            "recipient_restored_unavailable",
        ),
        (
            ExternalAgentMessageFailure::RecipientUnknown,
            "recipient_unknown",
        ),
        (ExternalAgentMessageFailure::Rejected, "rejected"),
    ] {
        let json = serde_json::to_value(failure).expect("serialize failure");
        assert_eq!(json, serde_json::json!(spelling));
        assert_eq!(
            serde_json::from_value::<ExternalAgentMessageFailure>(json)
                .expect("deserialize failure"),
            failure
        );
    }
}

/// Ensures harness role info remains backward compatible when role descriptions
/// are omitted.
#[test]
fn harness_role_info_role_description_is_optional_and_round_trips() {
    // Older harnesses only send `description`; the new free-form role metadata
    // must default cleanly while preserving the technical description field.
    let legacy: HarnessRoleInfo = serde_json::from_value(serde_json::json!({
        "name": "engineer",
        "description": "model=openai/gpt-4.1, effort=high"
    }))
    .expect("decode legacy role info");
    assert_eq!(legacy.name, "engineer");
    assert_eq!(legacy.role_description, None);

    let with_description = HarnessRoleInfo {
        name: "deep".to_owned(),
        description: "model=openai/gpt-4.1, effort=xhigh".to_owned(),
        role_description: Some("Deep investigation mode".to_owned()),
        details: Some(HarnessRoleDetails {
            inference_compaction: None,
            compactions: Vec::new(),
            configured_model: Some("openai/gpt-4.1".into()),
            model: Some("openai/gpt-4.1".into()),
            params: ModelParams {
                effort: crate::ReasoningSelection::native(NativeReasoningEffort::High),
                verbosity: Verbosity::Medium,
                thinking_summary: ThinkingSummary::Auto,
                service_tier: Some(ServiceTier::Fast),
            },
            tools: Some(vec![ToolName::new("read")]),
            enable_tool_groups: vec![ToolGroupName::new("pim")],
            disable_tool_groups: vec![ToolGroupName::new("shell")],
            enable_tools: vec![ToolName::new("web_search")],
            disable_tools: vec![ToolName::new("shell")],
        }),
    };
    let json = serde_json::to_value(&with_description).expect("serialize role info");
    assert_eq!(json["role_description"], "Deep investigation mode");
    assert_eq!(json["details"]["configured_model"], "openai/gpt-4.1");
    assert_eq!(json["details"]["model"], "openai/gpt-4.1");
    assert_eq!(json["details"]["params"]["effort"]["requested"], "0.75");
    assert_eq!(
        json["details"]["params"]["effort"]["effective"],
        serde_json::json!({"kind": "native", "level": "high"})
    );
    assert_eq!(json["details"]["enable_tools"][0], "web_search");
    let decoded: HarnessRoleInfo = serde_json::from_value(json).expect("decode role info");
    assert_eq!(decoded, with_description);

    let without_description = serde_json::to_value(HarnessRoleInfo {
        role_description: None,
        ..with_description
    })
    .expect("serialize role info without metadata");
    assert!(without_description.get("role_description").is_none());
}

/// Ensures provider model metadata rejects missing context-window limits
/// required by scheduling/UI code.
#[test]
fn provider_model_info_requires_context_window() {
    // The harness uses provider snapshots as the only source of model UI
    // metadata, so context windows must be present instead of defaulted.
    let value = serde_json::json!({
        "id": "openai/gpt-4.1",
        "verbosities": ["medium"],
        "thinking_summaries": ["off"]
    });

    let error = serde_json::from_value::<ProviderModelInfo>(value)
        .expect_err("context_window should be required");
    assert!(
        error.to_string().contains("context_window"),
        "unexpected error: {error}"
    );
}

/// Context-limit telemetry must preserve its closed tags and optional evidence
/// across both supported durable wire encodings without introducing content.
#[test]
fn context_limit_telemetry_json_and_cbor_round_trip() {
    let mut telemetry = ContextLimitTelemetry {
        model: "openai/gpt-test".parse().expect("model"),
        operation: PromptOperation::StandaloneCompaction,
        transcript_delta_bytes: Some(ByteCount::new(8192)),
        advertised_context_window: Some(TokenCount::new(128_000)),
        provider_input_tokens: Some(TokenCount::new(127_000)),
        compaction_threshold: Some(TokenCount::new(115_200)),
        compaction_policy: ContextLimitCompactionPolicy::Threshold,
        recovery_eligible: false,
        action: ContextLimitAction::Terminal,
        observation: ContextLimitObservation::RejectedBelowAdvertisedLimit,
    };
    let json = serde_json::to_value(&telemetry).expect("json");
    assert_eq!(json["observation"], "rejected_below_advertised_limit");
    assert_eq!(json["provider_input_tokens"], 127_000);
    assert_eq!(
        serde_json::from_value::<ContextLimitTelemetry>(json).expect("json decode"),
        telemetry
    );
    let mut cbor = Vec::new();
    ciborium::into_writer(&telemetry, &mut cbor).expect("cbor");
    assert_eq!(
        ciborium::from_reader::<ContextLimitTelemetry, _>(cbor.as_slice()).expect("cbor decode"),
        telemetry
    );

    telemetry.transcript_delta_bytes = None;
    let json = serde_json::to_value(&telemetry).expect("JSON without transcript delta");
    assert!(json.get("transcript_delta_bytes").is_none());
    assert_eq!(
        serde_json::from_value::<ContextLimitTelemetry>(json).expect("missing JSON field decodes"),
        telemetry
    );
    let mut cbor = Vec::new();
    ciborium::into_writer(&telemetry, &mut cbor).expect("CBOR without transcript delta");
    assert_eq!(
        ciborium::from_reader::<ContextLimitTelemetry, _>(cbor.as_slice())
            .expect("missing CBOR field decodes"),
        telemetry
    );
}

/// The durable standalone output-limit projection must preserve every approved
/// accounting and inspection field across both journal encodings.
#[test]
fn standalone_compaction_incomplete_round_trips_in_json_and_cbor() {
    let failed = AgentStandaloneCompactionFailed {
        agent_id: agent_id("agent-incomplete"),
        transaction_id: CompactionTransactionId::parse("ct-incomplete").expect("transaction"),
        cut: AgentHead::Node(NodeId::new(7)),
        reason: StandaloneCompactionFailureReason::OutputLengthExceeded,
        resume_through: Some(AgentHead::Node(NodeId::new(6))),
        context_retreat: None,
        output_length_continuation: None,
        error_category: None,
        incomplete_response: Some(Box::new(StandaloneCompactionIncomplete {
            agent_prompt_id: test_agent_prompt_id("ap-incomplete"),
            output_items: vec![ContextItem::Reasoning(
                OpaqueProviderItem::from_raw_json(
                    r#"{"type":"reasoning","id":"rs_1","summary":[],"content":[{"type":"reasoning_text","text":"partial"}]}"#,
                )
                .expect("opaque reasoning"),
            )],
            usage: Some(ProviderTokenUsage {
                prompt_sent_tokens: 17,
                response_received_tokens: 9,
                ..Default::default()
            }),
            provider_response_id: Some("resp-incomplete".to_owned()),
            provider_attempt: ProviderAttempt::new(3).expect("attempt"),
            backend: ProviderBackend {
                kind: ProviderBackendKind::PublicResponses,
                base_url: "https://api.openai.com/v1".to_owned(),
                transport: ProviderBackendTransport::Websocket,
                stale_chain_fallback: false,
            },
        })),
    };

    let json = serde_json::to_value(&failed).expect("JSON encode");
    assert_eq!(
        serde_json::from_value::<AgentStandaloneCompactionFailed>(json).expect("JSON decode"),
        failed
    );
    let mut cbor = Vec::new();
    ciborium::into_writer(&failed, &mut cbor).expect("CBOR encode");
    assert_eq!(
        ciborium::from_reader::<AgentStandaloneCompactionFailed, _>(cbor.as_slice())
            .expect("CBOR decode"),
        failed
    );
}

/// Ensures JSON-to-CBOR conversion preserves unsigned integer precision above
/// the exact range of IEEE-754 floats.
#[test]
fn json_to_cbor_preserves_large_unsigned_integers() {
    let max = serde_json::json!(u64::MAX);
    assert_eq!(
        json_to_cbor(&max),
        CborValue::Integer(ciborium::value::Integer::from(u64::MAX))
    );

    let above_precise_float = serde_json::json!(9_007_199_254_740_993_u64);
    assert_eq!(
        json_to_cbor(&above_precise_float),
        CborValue::Integer(ciborium::value::Integer::from(9_007_199_254_740_993_u64))
    );
}

/// Ensures valid tool identifiers are accepted by the ToolName validator.
#[test]
fn tool_name_accepts_valid_names() {
    assert!(ToolName::try_new("read").is_some());
    assert!(ToolName::try_new("shell").is_some());
    assert!(ToolName::try_new("my_tool_2").is_some());
    assert!(ToolName::try_new("Echo").is_some());
}

/// Ensures ToolName rejects empty names and names with unsupported separators
/// or whitespace.
#[test]
fn tool_name_rejects_invalid_names() {
    assert!(ToolName::try_new("").is_none());
    assert!(ToolName::try_new("fs.read").is_none());
    assert!(ToolName::try_new("my tool").is_none());
    assert!(ToolName::try_new("a-b").is_none());
    assert!(ToolName::try_new("tool/name").is_none());
}

/// Ensures the panicking ToolName constructor fails fast on invalid
/// identifiers.
#[test]
#[should_panic(expected = "invalid tool name")]
fn tool_name_new_panics_on_invalid() {
    let _ = ToolName::new("bad.name");
}

/// Ensures ToolName enforces its maximum byte length.
#[test]
fn tool_name_rejects_overlong_input() {
    // ASCII alphanumerics that exceed the cap must be rejected even
    // though they pass the character-class check.
    let long = "a".repeat(ToolName::MAX_LEN + 1);
    assert!(ToolName::try_new(long).is_none());
    let at_cap = "a".repeat(ToolName::MAX_LEN);
    assert!(ToolName::try_new(at_cap).is_some());
}

/// Ensures model/tool policy tags accept lowercase namespaced values and reject
/// nondeterministic spellings such as uppercase or whitespace.
#[test]
fn model_and_tool_tags_validate_namespaced_lowercase_values() {
    assert!(ModelTag::try_new("shell:chatgpt").is_some());
    assert!(ToolTag::try_new("shell:edit:apply_patch").is_some());
    assert!(ToolTag::try_new("tools:custom-text").is_some());
    assert!(ModelTag::try_new("Shell:ChatGPT").is_none());
    assert!(ToolTag::try_new("shell edit").is_none());
    assert!(ToolTag::try_new("a".repeat(ToolTag::MAX_LEN + 1)).is_none());
}

/// Ensures tool group names enforce the same valid identifier shape as tool
/// names.
#[test]
fn tool_group_name_accepts_valid_names() {
    assert!(ToolGroupName::try_new("mail").is_some());
    assert!(ToolGroupName::try_new("project_tools_2").is_some());
    assert!(ToolGroupName::try_new("Ops").is_some());
}

/// Ensures invalid tool group names cannot enter the protocol through fallible
/// construction.
#[test]
fn tool_group_name_rejects_invalid_names() {
    assert!(ToolGroupName::try_new("").is_none());
    assert!(ToolGroupName::try_new("mail.send").is_none());
    assert!(ToolGroupName::try_new("mail send").is_none());
    assert!(ToolGroupName::try_new("mail-send").is_none());
    assert!(ToolGroupName::try_new("mail/send").is_none());
}

/// Ensures overlong tool group names are rejected before they can be
/// serialized.
#[test]
fn tool_group_name_rejects_overlong_input() {
    let long = "a".repeat(ToolGroupName::MAX_LEN + 1);
    assert!(ToolGroupName::try_new(long).is_none());
    let at_cap = "a".repeat(ToolGroupName::MAX_LEN);
    assert!(ToolGroupName::try_new(at_cap).is_some());
}

/// Ensures event-delivery helpers preserve replay/live state and expose the
/// wrapped event.
#[test]
fn event_delivery_helpers_expose_replay_marker_and_inner_event() {
    // The replay marker is the contract side-effecting consumers rely on to
    // skip historical frames; live and direct deliveries must not carry it.
    let inner = sample_session_started();
    let message =
        HarnessOutputMessage::deliver_live(UnixMicros::new(1_700_000_000_000_000), inner.clone());

    let delivery = message.as_delivery().expect("delivery payload");
    assert!(!delivery.is_replay());
    assert_eq!(delivery.event(), &inner);
    assert_eq!(message.clone().into_delivered_event(), Some(inner.clone()));

    let replayed = HarnessOutputMessage::deliver_replay(
        UnixMicros::new(1_700_000_000_000_000),
        sample_session_started(),
    );
    assert!(replayed.as_delivery().expect("delivery").is_replay());

    let direct = HarnessOutputMessage::deliver(sample_session_started());
    assert!(!direct.as_delivery().expect("delivery").is_replay());

    let non_delivery = HarnessOutputMessage::Disconnect(Disconnect { reason: None });
    assert_eq!(non_delivery.as_delivery(), None);
    assert_eq!(non_delivery.into_delivered_event(), None);
}

/// Context-bearing shell completions default durable while UI-only completions
/// remain transient, preventing `!!` commands from entering replay journals.
#[test]
fn shell_completion_persistence_default_tracks_context_inclusion() {
    let completion = |include_in_context| {
        Event::ShellCommandFinished(ShellCommandFinished {
            command_id: ShellCommandId::parse("shell-default")
                .expect("test identifier must satisfy its grammar"),
            session_id: SessionId::parse("session-default")
                .expect("test identifier must satisfy its grammar"),
            command: "printf output".to_owned(),
            include_in_context,
            target_agent_id: Some(
                AgentId::parse("agent-default").expect("test identifier must satisfy its grammar"),
            ),
            output: "output".to_owned(),
            exit_code: Some(0),
            cancelled: false,
        })
    };

    assert!(completion(true).defaults_to_persist());
    assert!(!completion(false).defaults_to_persist());
}

/// Ensures positive default-persistence classification separates live-only and
/// durable event families.
#[test]
fn event_defaults_to_persist_separates_live_only_and_durable_kinds() {
    // The set named by `defaults_to_persist` is the contract the harness relies
    // on when a component publishes without explicit persistence metadata.
    // Lock it down here so any future edit to the matcher is intentional.
    let transient = [
        Event::ProviderResponseUpdated(ProviderResponseUpdated {
            agent_prompt_id: test_agent_prompt_id("sp-1"),
            agent_id: agent_id("engineer_abcd1234"),
            deltas: Vec::new(),
            compaction: None,
            status: None,
            response_stats: None,
            originator: PromptOriginator::User,
        }),
        Event::ToolProgress(ToolProgress {
            call_id: "call-1".into(),
            tool_name: ToolName::new("shell"),
            message: Some("running".to_owned()),
            progress: None,
            display: None,
        }),
        Event::ToolProgressReported(ToolProgress {
            call_id: "call-1".into(),
            tool_name: ToolName::new("shell"),
            message: Some("provider running".to_owned()),
            progress: None,
            display: None,
        }),
        Event::ShellCommandProgressReported(ShellCommandProgress {
            command_id: ShellCommandId::parse("shell-progress")
                .expect("test identifier must satisfy its grammar"),
            stream: ShellStream::Stdout,
            chunk: "provider running".to_owned(),
            target_agent_id: Some(agent_id("worker")),
        }),
        Event::ShellCommandFinishedReported(ShellCommandFinished {
            command_id: ShellCommandId::parse("shell-finished")
                .expect("test identifier must satisfy its grammar"),
            session_id: test_session_id("s1"),
            command: "pwd".to_owned(),
            include_in_context: false,
            target_agent_id: Some(agent_id("worker")),
            output: "/tmp\n".to_owned(),
            exit_code: Some(0),
            cancelled: false,
        }),
        Event::ToolError(ToolError {
            captured_output: None,
            presentation: Default::default(),
            call_id: "call-1".into(),
            tool_name: ToolName::new("read"),
            tool_type: ToolType::Function,
            message: "failed".to_owned(),
            details: None,
            display: None,
            originator: PromptOriginator::User,
        }),
        Event::ActionSchemaDeclared(ActionSchemaDeclared {
            schema: action_schema_fixture(),
        }),
        Event::ActionSchemaPublished(ActionSchemaPublished {
            extension_name: test_extension_name("std-email"),
            instance_id: 7.into(),
            schema: action_schema_fixture(),
        }),
        Event::ActionInvoke(ActionInvoke {
            invocation_id: ActionInvocationId::parse("act-1")
                .expect("test identifier must satisfy its grammar"),
            session_id: test_session_id("s1"),
            extension_name: test_extension_name("std-email"),
            instance_id: 7.into(),
            action_id: "email.out.list".to_owned(),
            raw_line: ":email out list".to_owned(),
            argv: Vec::new(),
            arguments: CborValue::Map(Vec::new()),
        }),
        Event::ActionResultReported(ActionResult {
            invocation_id: ActionInvocationId::parse("act-report-1")
                .expect("test identifier must satisfy its grammar"),
            action_id: "email.out.list".to_owned(),
            output: ActionOutput::Text {
                text: "reported output".to_owned(),
            },
        }),
        Event::ActionResult(ActionResult {
            invocation_id: ActionInvocationId::parse("act-1")
                .expect("test identifier must satisfy its grammar"),
            action_id: "email.out.list".to_owned(),
            output: ActionOutput::Text {
                text: "ok".to_owned(),
            },
        }),
        Event::ActionErrorReported(ActionError {
            invocation_id: ActionInvocationId::parse("act-report-2")
                .expect("test identifier must satisfy its grammar"),
            action_id: "email.out.list".to_owned(),
            message: "reported failure".to_owned(),
            details: None,
        }),
        Event::ActionError(ActionError {
            invocation_id: ActionInvocationId::parse("act-2")
                .expect("test identifier must satisfy its grammar"),
            action_id: "email.out.list".to_owned(),
            message: "nope".to_owned(),
            details: None,
        }),
        Event::ExtPromptFragmentPublish(ExtPromptFragmentPublish {
            fragment: PromptFragment::new(
                "extension.instructions",
                PromptPriority::new(10),
                "runtime instructions",
            ),
        }),
        Event::UiPromptDraft(UiPromptDraft {
            session_id: test_session_id("s1"),
            target_agent_id: Some(agent_id("agent-1")),
            text: Some("draft".to_owned()),
        }),
        Event::UiPromptSubmitted(UiPromptSubmitted {
            response_schema: None,
            delivery_delay: None,
            literal: false,
            session_id: test_session_id("s1"),
            text: "hi".to_owned(),
            agent_id: agent_id("agent"),
            message_class: PromptMessageClass::User,
            originator: PromptOriginator::User,
            ctx_id: None,
        }),
        Event::AgentPromptQueued(AgentPromptQueued {
            agent_id: agent_id("worker"),
            text: "queued".to_owned(),
            message_class: PromptMessageClass::User,
            retain_on_user_cancel: false,
        }),
        Event::AgentPromptRecalled(AgentPromptRecalled {
            recall_intent: None,
            agent_id: agent_id("worker"),
            text: "queued".to_owned(),
        }),
        Event::AgentPromptRejected(AgentPromptRejected {
            class_index: None,
            agent_id: agent_id("worker"),
            message_class: PromptMessageClass::User,
            message: "no provider models".to_owned(),
        }),
        Event::AgentPromptTerminated(AgentPromptTerminated {
            automatic_compaction_decision: None,
            agent_id: agent_id("worker"),
            agent_prompt_id: test_agent_prompt_id("sp-stale"),
            reason: AgentPromptTerminationReason::Stale,
            originator: PromptOriginator::User,
        }),
    ];
    for event in &transient {
        assert!(
            !event.defaults_to_persist(),
            "{} should default to transient",
            event.name()
        );
    }

    let durable = [
        Event::SessionStarted(SessionStarted {
            session_id: test_session_id("s1"),
            reason: SessionStartReason::Initial,
        }),
        Event::AgentPromptSubmitted(AgentPromptSubmitted {
            internal_content: None,
            delayed: false,
            inference_activation: false,
            agent_id: agent_id("worker"),
            text: "hi".to_owned(),
            trusted_internal_spans: Vec::new(),
            message_class: PromptMessageClass::User,
            internal_kind: None,
            originator: PromptOriginator::User,
            submission_source: PromptSubmissionSource::HumanUi,
            display_name: None,
            ctx_id: None,
        }),
        Event::SessionAgentLoaded(SessionAgentLoaded {
            main: false,
            agent_initialization_id: AgentInitializationId::parse("test-init")
                .expect("test identifier must be valid"),

            session_id: test_session_id("s1"),
            agent_id: agent_id("worker"),
            ephemeral: false,
        }),
        Event::AgentMetadataSet(AgentMetadataSet {
            agent_id: agent_id("worker"),
            key: AgentMetadataKey::new("ext_core-shell_cwd"),
            value: CborValue::Text("/tmp".to_owned()),
            inheritable: true,
            mutation_id: None,
        }),
        Event::AgentMetadataUnset(AgentMetadataUnset {
            agent_id: agent_id("worker"),
            key: AgentMetadataKey::new("ext_core-shell_cwd"),
        }),
    ];
    for event in &durable {
        assert!(
            event.defaults_to_persist(),
            "{} should be durable",
            event.name()
        );
    }
}

/// Ensures legacy tool-result events without an explicit kind deserialize as
/// final results.
#[test]
fn tool_result_kind_defaults_to_final_for_legacy_events() {
    let result: ToolResult = serde_json::from_value(serde_json::json!({
        "call_id": "call-1",
        "tool_name": "read",
        "tool_type": "function",
        "result": "ok",
        "originator": { "kind": "user" }
    }))
    .expect("legacy tool result decodes");
    assert_eq!(result.kind, ToolResultKind::Final);
}

/// Ensures prompt messages remain backward compatible by defaulting omitted
/// class to user.
#[test]
fn prompt_message_class_defaults_to_user_when_omitted() {
    let prompt: UiPromptSubmitted = serde_json::from_value(serde_json::json!({
        "session_id": "s1",
        "text": "legacy",
        "agent_id": "agent",
        "originator": { "kind": "user" }
    }))
    .expect("ui prompt decodes");
    assert_eq!(prompt.message_class, PromptMessageClass::User);
    assert!(!prompt.message_class.is_internal());

    let submitted: AgentPromptSubmitted = serde_json::from_value(serde_json::json!({
        "agent_id": "worker",
        "text": "submitted",
        "submission_source": "human_ui"
    }))
    .expect("agent prompt decodes");
    assert_eq!(submitted.message_class, PromptMessageClass::User);
    assert_eq!(submitted.originator, PromptOriginator::User);
    assert_eq!(submitted.internal_kind, None);

    let queued: AgentPromptQueued = serde_json::from_value(serde_json::json!({
        "agent_id": "worker",
        "text": "queued"
    }))
    .expect("queued prompt decodes");
    assert_eq!(queued.message_class, PromptMessageClass::User);

    let internal = serde_json::to_value(AgentPromptSteered {
        internal_content: None,
        delayed: false,
        self_compaction_terminal: None,
        inference_activation: false,
        submission_source: PromptSubmissionSource::HarnessInternal,
        agent_id: agent_id("worker"),
        text: "<tau_internal>Tool call `bg` completed. Its result is queued. Call `wait` to consume it when useful; otherwise, you can leave it queued.</tau_internal>".into(),
        trusted_internal_spans: Vec::new(),
        message_class: PromptMessageClass::Internal,
        internal_kind: None,
        ctx_id: None,
    })
    .expect("serialize steered prompt");
    assert_eq!(internal["message_class"], serde_json::json!("internal"));
    assert!(internal.get("internal_kind").is_none());
}

/// Durable prompt provenance is required so replay never guesses which
/// provider presentation applies to an accepted prompt.
#[test]
fn durable_prompts_require_submission_source() {
    let missing_source = serde_json::json!({
        "agent_id": "worker",
        "text": "submitted"
    });
    assert!(
        serde_json::from_value::<AgentPromptSubmitted>(missing_source).is_err(),
        "submitted prompt without typed provenance must not decode"
    );
    assert!(
        serde_json::from_value::<PromptSubmissionSource>(serde_json::json!("legacy")).is_err(),
        "removed compatibility provenance must not decode"
    );
    let missing_source = serde_json::json!({
        "agent_id": "worker",
        "text": "steered"
    });
    assert!(
        serde_json::from_value::<AgentPromptSteered>(missing_source).is_err(),
        "steered prompt without typed provenance must not decode"
    );

    let submitted = AgentPromptSubmitted {
        internal_content: None,
        delayed: false,
        inference_activation: true,
        agent_id: agent_id("worker"),
        text: "submitted".to_owned(),
        trusted_internal_spans: Vec::new(),
        message_class: PromptMessageClass::User,
        internal_kind: None,
        originator: PromptOriginator::User,
        submission_source: PromptSubmissionSource::HumanUi,
        display_name: None,
        ctx_id: None,
    };
    let steered = AgentPromptSteered {
        internal_content: None,
        delayed: false,
        self_compaction_terminal: None,
        inference_activation: true,
        submission_source: PromptSubmissionSource::HumanUi,
        agent_id: agent_id("worker"),
        text: "steered".to_owned(),
        trusted_internal_spans: Vec::new(),
        message_class: PromptMessageClass::User,
        internal_kind: None,
        ctx_id: None,
    };
    let encoded = serde_json::to_value(&submitted).expect("serialize submitted prompt");
    assert_eq!(encoded["submission_source"], serde_json::json!("human_ui"));
    assert!(encoded.get("delayed").is_none());
    assert_eq!(
        serde_json::from_value::<AgentPromptSubmitted>(encoded).expect("decode submitted prompt"),
        submitted
    );
    let mut encoded = Vec::new();
    ciborium::into_writer(&submitted, &mut encoded).expect("serialize submitted prompt as CBOR");
    let mut value =
        ciborium::from_reader::<ciborium::Value, _>(encoded.as_slice()).expect("decode CBOR value");
    let ciborium::Value::Map(fields) = &mut value else {
        panic!("submitted prompt must encode as a CBOR map");
    };
    fields.retain(|(key, _)| key != &ciborium::Value::Text("submission_source".to_owned()));
    encoded.clear();
    ciborium::into_writer(&value, &mut encoded).expect("encode old submitted prompt shape");
    assert!(
        ciborium::from_reader::<AgentPromptSubmitted, _>(encoded.as_slice()).is_err(),
        "old journal prompt without typed provenance must not decode"
    );

    let encoded = serde_json::to_value(&steered).expect("serialize steered prompt");
    assert_eq!(encoded["submission_source"], serde_json::json!("human_ui"));
    assert!(encoded.get("delayed").is_none());
    assert_eq!(
        serde_json::from_value::<AgentPromptSteered>(encoded).expect("decode steered prompt"),
        steered
    );
}

/// Harness-owned prompt kinds keep stable wire spellings while the alert tag
/// remains available on both durable prompt shapes.
#[test]
fn internal_prompt_kinds_round_trip_on_durable_prompts() {
    let submitted = AgentPromptSubmitted {
        internal_content: None,
        delayed: false,
        inference_activation: true,
        agent_id: agent_id("worker"),
        text: "compact soon".to_owned(),
        trusted_internal_spans: Vec::new(),
        message_class: PromptMessageClass::Internal,
        internal_kind: Some(InternalPromptKind::ContextSizeAlert),
        originator: PromptOriginator::User,
        submission_source: PromptSubmissionSource::HarnessInternal,
        display_name: None,
        ctx_id: None,
    };
    let submitted_json = serde_json::to_value(&submitted).expect("serialize submitted alert");
    assert_eq!(
        submitted_json["internal_kind"],
        serde_json::json!("context_size_alert")
    );
    assert_eq!(
        serde_json::from_value::<AgentPromptSubmitted>(submitted_json)
            .expect("deserialize submitted alert")
            .internal_kind,
        Some(InternalPromptKind::ContextSizeAlert)
    );

    let steered = AgentPromptSteered {
        internal_content: None,
        delayed: false,
        self_compaction_terminal: None,
        inference_activation: true,
        submission_source: PromptSubmissionSource::HarnessInternal,
        agent_id: agent_id("worker"),
        text: "compact after tools".to_owned(),
        trusted_internal_spans: Vec::new(),
        message_class: PromptMessageClass::Internal,
        internal_kind: Some(InternalPromptKind::ContextSizeAlert),
        ctx_id: None,
    };
    let steered_json = serde_json::to_value(&steered).expect("serialize steered alert");
    assert_eq!(
        steered_json["internal_kind"],
        serde_json::json!("context_size_alert")
    );
    assert_eq!(
        serde_json::from_value::<AgentPromptSteered>(steered_json)
            .expect("deserialize steered alert")
            .internal_kind,
        Some(InternalPromptKind::ContextSizeAlert)
    );

    let completion_kind = serde_json::to_value(InternalPromptKind::BackgroundToolCompletion)
        .expect("serialize background completion kind");
    assert_eq!(
        completion_kind,
        serde_json::json!("background_tool_completion")
    );
    assert_eq!(
        serde_json::from_value::<InternalPromptKind>(completion_kind)
            .expect("deserialize background completion kind"),
        InternalPromptKind::BackgroundToolCompletion
    );
}

/// Ephemeral-agent markers default false and compact on the wire while the
/// required creation correlation remains explicit.
#[test]
fn ephemeral_agent_fields_default_false_and_skip_serializing() {
    let create: UiCreateAgent = serde_json::from_value(serde_json::json!({
        "request_id": "create-1",
        "session_id": "s1",
        "role": "engineer"
    }))
    .expect("create-agent");
    assert!(!create.ephemeral);

    let started = AgentStarted {
        creator: Some(AgentCreator::default()),

        agent_id: AgentId::parse("agent-1").expect("agent id"),
        parent_agent: None,
        role: "engineer".to_owned(),
        display_name: None,
        metadata: Vec::new(),
        ephemeral: false,
    };
    let json = serde_json::to_value(&started).expect("serialize started");
    assert!(json.get("ephemeral").is_none());

    let loaded = SessionAgentLoaded {
        main: false,
        agent_initialization_id: AgentInitializationId::parse("test-init")
            .expect("test identifier must be valid"),

        session_id: test_session_id("s1"),
        agent_id: AgentId::parse("agent-1").expect("agent id"),
        ephemeral: true,
    };
    let json = serde_json::to_value(&loaded).expect("serialize loaded");
    assert_eq!(json["ephemeral"], serde_json::json!(true));
}

/// Tool specs default to enabled and omit default-valued fields for compact
/// extension registration payloads.
#[test]
fn tool_spec_defaults_and_background_support() {
    assert!(
        serde_json::from_value::<ToolSpec>(serde_json::json!({
            "name": "old-tool", "tool_type": "function"
        }))
        .is_err(),
        "protocol 28 requires an explicit cancellation capability"
    );
    let parsed: ToolSpec = serde_json::from_value(serde_json::json!({
        "cancellable": false,
        "name": "echo",
        "description": "Echo a payload",
        "tool_type": "function"
    }))
    .expect("deserialize tool spec");
    assert!(parsed.enabled_by_default);

    let serialized = serde_json::to_value(&parsed).expect("serialize tool spec");
    assert!(serialized.get("enabled_by_default").is_none());
    assert!(serialized.get("background_support").is_none());
    assert_eq!(parsed.background_support, None);
    assert_eq!(
        BackgroundSupport::default_effective(),
        BackgroundSupport::MinForegroundSeconds(2)
    );

    let backgrounded: ToolSpec = serde_json::from_value(serde_json::json!({
        "cancellable": false,
        "name": "agent_start",
        "tool_type": "function",
        "background_support": "instant"
    }))
    .expect("deserialize background support");
    assert_eq!(
        backgrounded.background_support,
        Some(BackgroundSupport::Instant)
    );

    let disabled = ToolSpec {
        exec_signature: None,
        cancellable: false,
        provider_scope: None,
        name: ToolName::new("echo"),
        model_visible_name: None,
        description: Some("Echo a payload".to_owned()),
        tool_type: ToolType::Function,
        parameters: None,
        format: None,
        tags: Vec::new(),
        enabled_by_default: false,
        background_support: None,
        examples: Vec::new(),
    };
    let serialized = serde_json::to_value(&disabled).expect("serialize disabled tool spec");
    assert_eq!(
        serialized["enabled_by_default"],
        serde_json::Value::Bool(false)
    );
}

/// Prompt fragment primitives are transparent on the wire so config and
/// extension JSON can stay simple: priorities are numbers and prompt contents
/// are plain strings.
#[test]
fn prompt_fragment_primitives_serde_as_simple_values() {
    let priority: PromptPriority =
        serde_json::from_value(serde_json::json!(42)).expect("deserialize prompt priority");
    let content: PromptContent =
        serde_json::from_value(serde_json::json!("Use care")).expect("deserialize prompt content");

    assert_eq!(priority.get(), 42);
    assert_eq!(content.as_str(), "Use care");
    assert_eq!(
        serde_json::to_value(priority).expect("serialize prompt priority"),
        serde_json::json!(42)
    );
    assert_eq!(
        serde_json::to_value(content).expect("serialize prompt content"),
        serde_json::json!("Use care")
    );
}

fn echo_tool_spec() -> ToolSpec {
    ToolSpec {
        exec_signature: None,
        cancellable: false,
        provider_scope: None,
        name: ToolName::new("echo"),
        model_visible_name: None,
        description: Some("Echo a payload".to_owned()),
        tool_type: ToolType::Function,
        parameters: None,
        format: None,
        tags: Vec::new(),
        enabled_by_default: true,
        background_support: None,
        examples: Vec::new(),
    }
}

/// `tool.registration_declared` remains compatible with extensions that omit
/// prompt fragments, while newer extensions can attach one ordered prompt
/// fragment.
#[test]
fn tool_registration_declaration_prompt_is_optional_and_round_trips_when_present() {
    let without_prompt: ToolRegistrationDeclared = serde_json::from_value(serde_json::json!({
        "tool": {
            "cancellable": false,
            "name": "echo",
            "description": "Echo a payload",
            "tool_type": "function"
        }
    }))
    .expect("deserialize tool registration declaration without prompt");
    assert_eq!(without_prompt.prompt_fragment, None);

    let with_prompt = ToolRegistrationDeclared {
        tool: echo_tool_spec(),
        tool_group: None,
        prompt_fragment: Some(PromptFragment::new(
            "echo.instructions",
            PromptPriority::new(7),
            "Prefer the echo tool for echo requests.",
        )),
    };
    let json = serde_json::to_value(&with_prompt).expect("serialize tool declaration with prompt");
    assert_eq!(json["prompt_fragment"]["priority"], serde_json::json!(7));
    assert_eq!(
        json["prompt_fragment"]["template"],
        serde_json::json!("Prefer the echo tool for echo requests.")
    );
    let decoded: ToolRegistrationDeclared =
        serde_json::from_value(json).expect("decode prompt fragment");
    assert_eq!(decoded, with_prompt);
}

/// `StartAgentRequest` leaves role selection to the harness when omitted.
#[test]
fn start_agent_request_role_is_optional() {
    let parsed: StartAgentRequest = serde_json::from_value(serde_json::json!({
        "query_id": "q1",
        "instruction": "summarize"
    }))
    .expect("deserialize start-agent request");
    assert_eq!(parsed.role, None);
}

/// `Verbosity::next_in` mirrors `NativeReasoningEffort::next_in`. Even though
/// the CLI doesn't bind a cycle key for verbosity today, the helper is part of
/// the public API and the protocol tests should pin the same wrap /
/// skip / empty-allowed-set behaviour effort relies on.
#[test]
fn verbosity_next_in_skips_disallowed_levels_and_wraps() {
    use Verbosity::*;
    let canonical = [Low, Medium, High];

    assert_eq!(Low.next_in(&canonical), Medium);
    assert_eq!(High.next_in(&canonical), Low);

    let only_low_high = [Low, High];
    assert_eq!(Low.next_in(&only_low_high), High);
    assert_eq!(High.next_in(&only_low_high), Low);

    let pinned = [Medium];
    assert_eq!(Low.next_in(&pinned), Medium);
    assert_eq!(Medium.next_in(&pinned), Medium);

    assert_eq!(Medium.next_in(&[]), Medium.next());
}

/// `ThinkingSummary` parses from / displays through the canonical
/// wire forms used by commands and harness role config.
#[test]
fn thinking_summary_round_trips_through_display_and_from_str() {
    use ThinkingSummary::*;
    for level in [Off, Auto, Concise, Detailed] {
        let s = level.to_string();
        assert_eq!(s.parse::<ThinkingSummary>().ok(), Some(level));
    }
    assert!("bogus".parse::<ThinkingSummary>().is_err());
}

/// Reasoning intensity uses canonical exact-millionth decimal strings.
#[test]
fn reasoning_intensity_round_trips_canonical_decimals() {
    let value = "1.150001"
        .parse::<crate::ReasoningIntensity>()
        .expect("parse");
    assert_eq!(value.millionths(), 1_150_001);
    assert_eq!(value.to_string(), "1.150001");
    assert_eq!(
        serde_json::to_string(&value).expect("serialize"),
        r#""1.150001""#
    );
    assert!("0.0000001".parse::<crate::ReasoningIntensity>().is_err());
}

/// Portable arithmetic retains out-of-range state and model selection clamps
/// once.
#[test]
fn reasoning_intent_adjusts_outside_nominal_range_and_maps_at_selection() {
    let delta = crate::ReasoningIntensityDelta::new(250_000).expect("nonzero");
    let requested =
        crate::ReasoningIntent::Intensity(crate::ReasoningIntensity::from_millionths(900_000))
            .adjust(delta);
    assert_eq!(requested.to_string(), "1.15");
    let capability = crate::ReasoningEffortCapability::mapped([
        NativeReasoningEffort::Low,
        NativeReasoningEffort::Medium,
        NativeReasoningEffort::High,
        NativeReasoningEffort::XHigh,
        NativeReasoningEffort::Max,
    ]);
    assert_eq!(
        capability.select(requested),
        crate::EffectiveReasoningEffort::Native(NativeReasoningEffort::Max)
    );
    assert_eq!(
        capability.select(crate::ReasoningIntent::Disabled),
        crate::EffectiveReasoningEffort::Native(NativeReasoningEffort::Low)
    );
    assert_eq!(
        capability.select(crate::ReasoningIntent::ProviderDefault),
        crate::EffectiveReasoningEffort::ProviderDefault(None)
    );
}

/// Standard mappings keep `0.5` medium-like across common native vocabularies
/// while preserving explicit sparse cut-point tiers.
#[test]
fn standard_reasoning_mappings_keep_half_intensity_medium_like() {
    for levels in [
        vec![
            NativeReasoningEffort::None,
            NativeReasoningEffort::Low,
            NativeReasoningEffort::Medium,
            NativeReasoningEffort::High,
        ],
        vec![
            NativeReasoningEffort::Low,
            NativeReasoningEffort::Medium,
            NativeReasoningEffort::High,
            NativeReasoningEffort::XHigh,
            NativeReasoningEffort::Max,
        ],
        vec![
            NativeReasoningEffort::None,
            NativeReasoningEffort::Minimal,
            NativeReasoningEffort::Low,
            NativeReasoningEffort::Medium,
            NativeReasoningEffort::High,
            NativeReasoningEffort::XHigh,
            NativeReasoningEffort::Max,
        ],
    ] {
        let capability = crate::ReasoningEffortCapability::mapped(levels);
        assert!(capability.is_valid());
        assert_eq!(
            capability.select(crate::ReasoningIntent::Intensity(
                crate::ReasoningIntensity::MEDIUM
            )),
            crate::EffectiveReasoningEffort::Native(NativeReasoningEffort::Medium)
        );
    }
}

/// The complete standard vocabulary gives medium both inward boundaries and
/// assigns every other exact cut point toward portable intensity `0.5`.
#[test]
fn standard_reasoning_mapping_owns_cut_points_toward_medium() {
    let capability = crate::ReasoningEffortCapability::mapped(crate::NativeReasoningEffort::ALL);
    let crate::ReasoningEffortControl::Mapped { mapping } = &capability.control else {
        panic!("standard levels must produce a mapped capability");
    };
    assert_eq!(
        mapping,
        &[
            crate::ReasoningEffortBand {
                from: crate::ReasoningIntensity::from_millionths(0),
                level: NativeReasoningEffort::None,
            },
            crate::ReasoningEffortBand {
                from: crate::ReasoningIntensity::from_millionths(100_000),
                level: NativeReasoningEffort::Minimal,
            },
            crate::ReasoningEffortBand {
                from: crate::ReasoningIntensity::from_millionths(200_000),
                level: NativeReasoningEffort::Low,
            },
            crate::ReasoningEffortBand {
                from: crate::ReasoningIntensity::from_millionths(350_000),
                level: NativeReasoningEffort::Medium,
            },
            crate::ReasoningEffortBand {
                from: crate::ReasoningIntensity::from_millionths(650_000),
                level: NativeReasoningEffort::High,
            },
            crate::ReasoningEffortBand {
                from: crate::ReasoningIntensity::from_millionths(800_000),
                level: NativeReasoningEffort::XHigh,
            },
            crate::ReasoningEffortBand {
                from: crate::ReasoningIntensity::from_millionths(900_000),
                level: NativeReasoningEffort::Max,
            },
        ]
    );

    for (millionths, expected) in [
        (0, NativeReasoningEffort::None),
        (99_999, NativeReasoningEffort::None),
        (100_000, NativeReasoningEffort::Minimal),
        (199_999, NativeReasoningEffort::Minimal),
        (200_000, NativeReasoningEffort::Low),
        (349_999, NativeReasoningEffort::Low),
        (350_000, NativeReasoningEffort::Medium),
        (500_000, NativeReasoningEffort::Medium),
        (650_000, NativeReasoningEffort::Medium),
        (650_001, NativeReasoningEffort::High),
        (800_000, NativeReasoningEffort::High),
        (800_001, NativeReasoningEffort::XHigh),
        (900_000, NativeReasoningEffort::XHigh),
        (900_001, NativeReasoningEffort::Max),
        (1_000_000, NativeReasoningEffort::Max),
    ] {
        assert_eq!(
            capability.select(crate::ReasoningIntent::Intensity(
                crate::ReasoningIntensity::from_millionths(millionths)
            )),
            crate::EffectiveReasoningEffort::Native(expected),
            "{millionths}"
        );
    }
}

/// Configured asymmetric cut points retain provider ownership, while exact
/// boundaries consistently belong to the interval nearer `0.5`.
#[test]
fn configured_reasoning_mapping_owns_asymmetric_cut_points_inward() {
    let capability = crate::ReasoningEffortCapability {
        control: crate::ReasoningEffortControl::Mapped {
            mapping: vec![
                crate::ReasoningEffortBand {
                    from: crate::ReasoningIntensity::from_millionths(0),
                    level: NativeReasoningEffort::Low,
                },
                crate::ReasoningEffortBand {
                    from: crate::ReasoningIntensity::from_millionths(400_000),
                    level: NativeReasoningEffort::Medium,
                },
                crate::ReasoningEffortBand {
                    from: crate::ReasoningIntensity::from_millionths(720_000),
                    level: NativeReasoningEffort::High,
                },
            ],
        },
        provider_default: None,
    };
    assert!(capability.is_valid());
    for (millionths, expected) in [
        (399_999, NativeReasoningEffort::Low),
        (400_000, NativeReasoningEffort::Medium),
        (720_000, NativeReasoningEffort::Medium),
        (720_001, NativeReasoningEffort::High),
    ] {
        assert_eq!(
            capability.select(crate::ReasoningIntent::Intensity(
                crate::ReasoningIntensity::from_millionths(millionths)
            )),
            crate::EffectiveReasoningEffort::Native(expected),
            "{millionths}"
        );
    }
}

/// An exact `0.5` cut point deterministically belongs to the newly starting
/// higher band, as selected for the otherwise directionless midpoint tie.
#[test]
fn configured_reasoning_mapping_assigns_half_to_higher_band() {
    let capability = crate::ReasoningEffortCapability {
        control: crate::ReasoningEffortControl::Mapped {
            mapping: vec![
                crate::ReasoningEffortBand {
                    from: crate::ReasoningIntensity::from_millionths(0),
                    level: NativeReasoningEffort::Low,
                },
                crate::ReasoningEffortBand {
                    from: crate::ReasoningIntensity::MEDIUM,
                    level: NativeReasoningEffort::High,
                },
            ],
        },
        provider_default: None,
    };
    assert!(capability.is_valid());
    assert_eq!(
        capability.select(crate::ReasoningIntent::Intensity(
            crate::ReasoningIntensity::from_millionths(499_999)
        )),
        crate::EffectiveReasoningEffort::Native(NativeReasoningEffort::Low)
    );
    assert_eq!(
        capability.select(crate::ReasoningIntent::Intensity(
            crate::ReasoningIntensity::MEDIUM
        )),
        crate::EffectiveReasoningEffort::Native(NativeReasoningEffort::High)
    );
}

/// Validation rejects a final cut point at `1.0`, because inward ownership
/// would leave its higher band unreachable after nominal-range clamping.
#[test]
fn reasoning_mapping_rejects_unreachable_upper_endpoint_band() {
    let capability = crate::ReasoningEffortCapability {
        control: crate::ReasoningEffortControl::Mapped {
            mapping: vec![
                crate::ReasoningEffortBand {
                    from: crate::ReasoningIntensity::from_millionths(0),
                    level: NativeReasoningEffort::Low,
                },
                crate::ReasoningEffortBand {
                    from: crate::ReasoningIntensity::from_millionths(1_000_000),
                    level: NativeReasoningEffort::Max,
                },
            ],
        },
        provider_default: None,
    };
    assert!(!capability.is_valid());
}

/// Fixed control proves the omitted-selector result, while structural
/// validation rejects missing or contradictory redundant default metadata.
#[test]
fn fixed_reasoning_control_freezes_its_level_for_provider_default() {
    let valid = crate::ReasoningEffortCapability {
        control: crate::ReasoningEffortControl::Fixed {
            level: NativeReasoningEffort::High,
        },
        provider_default: Some(NativeReasoningEffort::High),
    };
    assert!(valid.is_valid());
    assert_eq!(
        valid.select(crate::ReasoningIntent::ProviderDefault),
        crate::EffectiveReasoningEffort::ProviderDefault(Some(NativeReasoningEffort::High))
    );
    for provider_default in [None, Some(NativeReasoningEffort::Low)] {
        let invalid = crate::ReasoningEffortCapability {
            control: crate::ReasoningEffortControl::Fixed {
                level: NativeReasoningEffort::High,
            },
            provider_default,
        };
        assert!(!invalid.is_valid());
        assert_eq!(
            invalid.select(crate::ReasoningIntent::ProviderDefault),
            crate::EffectiveReasoningEffort::ProviderDefault(Some(NativeReasoningEffort::High))
        );
    }
}

/// Raw capability serde must preserve malformed mappings for entrywise harness
/// validation while the structural predicate rejects every forbidden shape.
#[test]
fn reasoning_effort_capability_serde_preserves_invalid_raw_mappings() {
    for mapping in [
        serde_json::json!([]),
        serde_json::json!([
            {"from": "0.1", "level": "low"}
        ]),
        serde_json::json!([
            {"from": "0.0", "level": "low"},
            {"from": "1.1", "level": "medium"}
        ]),
        serde_json::json!([
            {"from": "0.0", "level": "low"},
            {"from": "1.0", "level": "medium"}
        ]),
        serde_json::json!([
            {"from": "0.0", "level": "medium"},
            {"from": "0.5", "level": "low"}
        ]),
        serde_json::json!([
            {"from": "0.0", "level": "low"},
            {"from": "0.0", "level": "medium"}
        ]),
    ] {
        let value = serde_json::json!({
            "control": {
                "kind": "mapped",
                "mapping": mapping
            }
        });
        let capability: crate::ReasoningEffortCapability =
            serde_json::from_value(value.clone()).expect("raw capability remains decodable");
        assert!(!capability.is_valid(), "{value}");
        assert_eq!(
            serde_json::to_value(capability).expect("serialize raw capability"),
            value
        );
    }

    for value in [
        serde_json::json!({
            "control": {"kind": "unsupported"},
            "provider_default": "medium"
        }),
        serde_json::json!({
            "control": {"kind": "fixed", "level": "medium"}
        }),
        serde_json::json!({
            "control": {"kind": "fixed", "level": "medium"},
            "provider_default": "high"
        }),
        serde_json::json!({
            "control": {
                "kind": "mapped",
                "mapping": [{"from": "0.0", "level": "low"}]
            },
            "provider_default": "medium"
        }),
    ] {
        let capability: crate::ReasoningEffortCapability =
            serde_json::from_value(value.clone()).expect("raw capability remains decodable");
        assert!(!capability.is_valid(), "{value}");
        assert_eq!(
            serde_json::to_value(capability).expect("serialize raw capability"),
            value
        );
    }
}

/// A prompt parameter snapshot serializes both portable request and frozen
/// native result.
#[test]
fn model_params_serializes_frozen_reasoning_selection() {
    let json = serde_json::to_value(ModelParams {
        effort: crate::ReasoningSelection::native(NativeReasoningEffort::High),
        verbosity: Verbosity::Low,
        thinking_summary: ThinkingSummary::Concise,
        service_tier: Some(ServiceTier::Fast),
    })
    .expect("serialize");
    assert_eq!(json["effort"]["requested"], "0.75");
    assert_eq!(json["effort"]["effective"]["kind"], "native");
    assert_eq!(json["effort"]["effective"]["level"], "high");
}

/// Provider-facing tool responses must use the uniform header/body shape so
/// individual providers do not each invent their own CBOR rendering.
#[test]
fn tool_response_renders_headers_blank_line_and_body() {
    let response = ToolResponse::from_cbor(&CborValue::Map(vec![
        (
            CborValue::Text("path".to_owned()),
            CborValue::Text("/tmp/file".to_owned()),
        ),
        (
            CborValue::Text("total_lines".to_owned()),
            CborValue::Integer(2.into()),
        ),
        (
            CborValue::Text("line-numbered content".to_owned()),
            CborValue::Text("1 hello\n2 world".to_owned()),
        ),
    ]));

    assert_eq!(
        response.render(),
        "path: /tmp/file\ntotal_lines: 2\n\n1 hello\n2 world"
    );
}

/// Ensures ToolResponse renders conventional output fields as body text without
/// an extra label.
#[test]
fn tool_response_renders_output_field_as_body_without_label() {
    let response = ToolResponse::from_cbor(&CborValue::Map(vec![
        (
            CborValue::Text("status".to_owned()),
            CborValue::Integer(0.into()),
        ),
        (
            CborValue::Text("output".to_owned()),
            CborValue::Text("out stdout\nerr stderr".to_owned()),
        ),
    ]));

    assert_eq!(response.render(), "status: 0\n\nout stdout\nerr stderr");
}

/// Ensures ToolResponse rendering does not expose raw CBOR debug structure for
/// output fields.
#[test]
fn tool_response_output_field_hides_raw_data_from_rendered_body() {
    let response = ToolResponse::from_cbor(&CborValue::Map(vec![
        (
            CborValue::Text("format".to_owned()),
            CborValue::Text("name flags".to_owned()),
        ),
        (
            CborValue::Text("data".to_owned()),
            CborValue::Map(vec![
                (
                    CborValue::Text("format".to_owned()),
                    CborValue::Text("name flags".to_owned()),
                ),
                (
                    CborValue::Text("folders".to_owned()),
                    CborValue::Array(vec![CborValue::Text("INBOX selectable".to_owned())]),
                ),
            ]),
        ),
        (
            CborValue::Text("output".to_owned()),
            CborValue::Text("INBOX selectable".to_owned()),
        ),
    ]));

    assert_eq!(response.render(), "format: name flags\n\nINBOX selectable");
}

/// Ensures plain text tool responses render as body content without synthetic
/// headers.
#[test]
fn tool_response_leaves_plain_text_as_body_only() {
    let response = ToolResponse::from_cbor(&CborValue::Text("done".to_owned()));

    assert_eq!(response.render(), "done");
}

/// Ensures rendered array/map records remain visually separated for provider
/// readability.
#[test]
fn tool_response_separates_array_map_records_with_blank_lines() {
    let response = ToolResponse::from_cbor(&CborValue::Array(vec![
        CborValue::Map(vec![(
            CborValue::Text("name".to_owned()),
            CborValue::Text("first".to_owned()),
        )]),
        CborValue::Map(vec![(
            CborValue::Text("name".to_owned()),
            CborValue::Text("second".to_owned()),
        )]),
    ]));

    assert_eq!(response.render(), "name: first\n\nname: second");
}

/// Ensures arrays of scalar tool output values render compactly instead of as
/// noisy records.
#[test]
fn tool_response_keeps_scalar_arrays_compact() {
    let response = ToolResponse::from_cbor(&CborValue::Array(vec![
        CborValue::Text("name".to_owned()),
        CborValue::Text("description".to_owned()),
    ]));

    assert_eq!(response.render(), "name\ndescription");
}

/// Provider-visible rendering must not let header keys or values inject extra
/// records or raw terminal controls into model input.
#[test]
fn tool_response_escapes_header_controls() {
    let response = ToolResponse::from_cbor(&CborValue::Map(vec![(
        CborValue::Text("bad\nkey".to_owned()),
        CborValue::Text("value\r\u{1b}\0\t\u{85}".to_owned()),
    )]));

    assert_eq!(response.render(), "bad\\nkey: value\\r\\x1b\\0\\t\\u{85}");
}

/// Directly constructed ToolResponse headers still pass through render-time
/// sanitization so header values cannot inject lines or raw DEL controls.
#[test]
fn tool_response_escapes_direct_header_value_controls() {
    let response = ToolResponse {
        raw: CborValue::Null,
        headers: vec![ToolResponseHeader {
            key: "status".to_owned(),
            value: "ok\nforged: yes\u{7f}".to_owned(),
        }],
        body: String::new(),
    };

    assert_eq!(response.render(), "status: ok\\nforged: yes\\u{7f}");
}

/// Body sanitization is last-resort provider safety: it preserves legitimate
/// line-feed record separators but escapes other raw controls.
#[test]
fn tool_response_preserves_body_lfs_but_escapes_controls() {
    let response = ToolResponse::from_cbor(&CborValue::Text(
        "line 1\nline 2\r\u{1b}\0\t\u{85}".to_owned(),
    ));

    assert_eq!(response.render(), "line 1\nline 2\\r\\x1b\\0\\t\\u{85}");
}

/// Unicode line and paragraph separators are not ASCII LF record separators, so
/// they must be escaped in both headers and bodies before model-visible output.
#[test]
fn tool_response_escapes_unicode_line_separators() {
    let header_response = ToolResponse::from_cbor(&CborValue::Map(vec![(
        CborValue::Text("key\u{2028}next".to_owned()),
        CborValue::Text("value\u{2029}next".to_owned()),
    )]));
    let body_response = ToolResponse::from_cbor(&CborValue::Text(
        "line\u{2028}not-record\u{2029}end".to_owned(),
    ));

    assert_eq!(
        header_response.render(),
        "key\\u{2028}next: value\\u{2029}next"
    );
    assert_eq!(
        body_response.render(),
        "line\\u{2028}not-record\\u{2029}end"
    );
}

/// Metadata labels that are pushed into a multiline body still need single-line
/// escaping so a malicious key cannot forge additional labels.
#[test]
fn tool_response_escapes_multiline_body_labels() {
    let response = ToolResponse::from_cbor(&CborValue::Map(vec![(
        CborValue::Text("label\nforged".to_owned()),
        CborValue::Text("first\nsecond".to_owned()),
    )]));

    assert_eq!(response.render(), "label\\nforged:\nfirst\nsecond");
}

/// Binary fallback rendering stays bounded and does not leak raw bytes into the
/// provider-visible transcript.
#[test]
fn tool_response_renders_bytes_as_bounded_placeholder() {
    let response = ToolResponse::from_cbor(&CborValue::Bytes(vec![0; 1024]));

    assert_eq!(response.render(), "<1024 bytes>");
}

/// Ensures a clear close name is suggested, while poor and tied matches are
/// suppressed so callers do not present misleading recovery hints.
#[test]
fn nearest_name_suggestion_is_conservative_and_tie_safe() {
    assert_eq!(
        nearest_name_suggestion("rea", ["read", "edit"].into_iter()),
        Some("read".to_owned())
    );
    assert_eq!(
        nearest_name_suggestion("xyz", ["read", "edit"].into_iter()),
        None
    );
    assert_eq!(
        nearest_name_suggestion("cat", ["bat", "cut"].into_iter()),
        None
    );
}

/// An exact candidate suppresses the hint even when a close alternative exists.
#[test]
fn nearest_name_suggestion_suppresses_exact_matches() {
    assert_eq!(nearest_name_suggestion("read", ["read"]), None);
    assert_eq!(nearest_name_suggestion("read", ["reed", "read"]), None);
}

/// Ensures suggestion work is bounded by observed candidate count, not only by
/// accepted short candidates after filtering.
#[test]
fn nearest_name_suggestion_suppresses_oversized_candidate_sets() {
    let candidates = (0..=MAX_SUGGESTION_CANDIDATES)
        .map(|idx| format!("{}-{idx}", "x".repeat(MAX_SUGGESTION_NAME_CHARS + 10)))
        .collect::<Vec<_>>();
    let suggestion = nearest_name_suggestion("read", candidates.iter().map(String::as_str));

    assert_eq!(suggestion, None);
}

/// Ensures overlong requested names and candidates are handled without scanning
/// or scoring unbounded strings.
#[test]
fn nearest_name_suggestion_suppresses_overlong_names() {
    let overlong = "r".repeat(MAX_SUGGESTION_NAME_CHARS + 1);
    assert_eq!(
        nearest_name_suggestion(&overlong, ["read"].into_iter()),
        None
    );
    assert_eq!(
        nearest_name_suggestion("reed", ["read", overlong.as_str()].into_iter()),
        Some("read".to_owned())
    );
}

/// Tool examples remain optional within the current protocol; declarations
/// still supply their required cancellation capability.
#[test]
fn tool_spec_examples_default_to_empty() {
    let value = serde_json::json!({
        "cancellable": false,
        "name": "read",
        "tool_type": "function"
    });

    let spec: ToolSpec = serde_json::from_value(value).expect("legacy tool spec");

    assert!(spec.examples.is_empty());
}

/// Ensures example metadata can round-trip when providers opt into it.
#[test]
fn tool_spec_examples_round_trip() {
    let spec = ToolSpec {
        exec_signature: None,
        cancellable: false,
        provider_scope: None,
        name: ToolName::new("edit"),
        model_visible_name: None,
        description: None,
        tool_type: ToolType::Function,
        parameters: None,
        format: None,
        tags: Vec::new(),
        enabled_by_default: true,
        background_support: None,
        examples: vec![ToolExample {
            id: "replace".to_owned(),
            title: Some("Replace".to_owned()),
            arguments: CborValue::Map(vec![(
                CborValue::Text("operation".to_owned()),
                CborValue::Text("replace".to_owned()),
            )]),
            note: Some("Use exact field names.".to_owned()),
            subcommand: Some(ToolExampleSelector {
                path: vec!["operation".to_owned()],
                value: CborValue::Text("replace".to_owned()),
            }),
        }],
    };

    let encoded = serde_json::to_value(&spec).expect("serialize");
    let decoded: ToolSpec = serde_json::from_value(encoded).expect("deserialize");

    assert_eq!(decoded, spec);
}
/// Provider tool-type metadata fails closed when omitted while preserving
/// explicit Function+Custom publication.
#[test]
fn provider_model_supported_tool_types_json_roundtrip() {
    let mut value = serde_json::json!({
        "id": "openai/model",
        "context_window": 1000,
        "verbosities": [],
        "thinking_summaries": [],
        "supports_compaction": false,
        "supports_standalone_compaction": false
    });
    let omitted: ProviderModelInfo =
        serde_json::from_value(value.clone()).expect("omitted model metadata");
    assert!(omitted.supported_tool_types.is_empty());
    assert!(omitted.input_modalities.is_empty());
    assert!(omitted.tool_result_modalities.is_empty());
    assert!(!omitted.supports_parallel_tool_calls);

    value["supported_tool_types"] = serde_json::json!(["function", "custom"]);
    value["input_modalities"] = serde_json::json!(["text", "image"]);
    value["tool_result_modalities"] = serde_json::json!(["text", "image"]);
    value["supports_parallel_tool_calls"] = serde_json::json!(false);
    let explicit: ProviderModelInfo =
        serde_json::from_value(value).expect("explicit model metadata");
    assert_eq!(
        explicit.supported_tool_types,
        [ToolType::Function, ToolType::Custom]
    );
    assert!(!explicit.supports_parallel_tool_calls);
    let encoded = serde_json::to_value(explicit).expect("serialize model metadata");
    assert_eq!(
        encoded["supported_tool_types"],
        serde_json::json!(["function", "custom"])
    );
    assert_eq!(
        encoded["input_modalities"],
        serde_json::json!(["text", "image"])
    );
    assert_eq!(
        encoded["tool_result_modalities"],
        serde_json::json!(["text", "image"])
    );
    assert_eq!(encoded["supports_parallel_tool_calls"], false);
}

/// An older provider's budget field is ignored, while the new declaration still
/// advertises standalone support in the shared wire shape.
#[test]
fn provider_model_ignores_retired_standalone_input_budget() {
    let legacy = serde_json::json!({
        "id": "openai/model",
        "context_window": 1000,
        "verbosities": [],
        "thinking_summaries": [],
        "supports_standalone_compaction": true,
        "standalone_compaction_prefix_budget": 100,
    });
    let model: ProviderModelInfo = serde_json::from_value(legacy).expect("older declaration");
    assert!(model.supports_explicit_standalone_compaction());
    let current = serde_json::to_value(model).expect("current declaration");
    assert_eq!(current["supports_standalone_compaction"], true);
    assert!(current.get("standalone_compaction_prefix_budget").is_none());
}

/// Compaction accounting must retain numeric current-schema counts across JSON
/// and CBOR without accepting the removed object representation.
#[test]
fn agent_compacted_accepts_only_numeric_token_accounting() {
    let current = serde_json::json!({
        "agent_id": "agent",
        "transaction_id": "ct-accounting",
        "compact_prompt_id": "ap-accounting",
        "model": "provider/model",
        "operation": "standalone_compaction",
        "cut": {"kind": "root"},
        "suffix_end": {"kind": "root"},
        "original_input_tokens": 11,
        "compaction_output_tokens": 7,
        "replacement_window": []
    });
    let compacted: AgentCompacted =
        serde_json::from_value(current.clone()).expect("decode current JSON record");
    assert_eq!(compacted.original_input_tokens, Some(TokenCount::new(11)));
    assert_eq!(compacted.compaction_output_tokens, Some(TokenCount::new(7)));

    let mut cbor = Vec::new();
    ciborium::into_writer(&current, &mut cbor).expect("encode current CBOR");
    let from_cbor: AgentCompacted =
        ciborium::from_reader(cbor.as_slice()).expect("decode current CBOR record");
    assert_eq!(from_cbor, compacted);

    let encoded = serde_json::to_value(compacted).expect("encode current compacted record");
    assert_eq!(encoded["original_input_tokens"], serde_json::json!(11));
    assert_eq!(encoded["compaction_output_tokens"], serde_json::json!(7));

    for field in ["original_input_tokens", "compaction_output_tokens"] {
        let mut legacy_object = current.clone();
        legacy_object[field] = serde_json::json!({"tokens": 11, "provenance": "provider_reported"});
        serde_json::from_value::<AgentCompacted>(legacy_object.clone())
            .expect_err("legacy JSON accounting object must be rejected");

        let mut cbor = Vec::new();
        ciborium::into_writer(&legacy_object, &mut cbor).expect("encode legacy CBOR object");
        ciborium::from_reader::<AgentCompacted, _>(cbor.as_slice())
            .expect_err("legacy CBOR accounting object must be rejected");
    }
}

/// The removed misleading output-token alias must follow the schema's normal
/// unknown-field behavior and leave optional output accounting absent.
#[test]
fn agent_compacted_ignores_removed_output_token_alias() {
    let legacy_alias = serde_json::json!({
        "agent_id": "agent",
        "transaction_id": "ct-accounting-alias",
        "compact_prompt_id": "ap-accounting-alias",
        "model": "provider/model",
        "operation": "standalone_compaction",
        "cut": {"kind": "root"},
        "suffix_end": {"kind": "root"},
        "original_input_tokens": 11,
        "compacted_input_tokens": 7,
        "replacement_window": []
    });
    let compacted: AgentCompacted =
        serde_json::from_value(legacy_alias.clone()).expect("ignore legacy JSON alias");
    assert_eq!(compacted.original_input_tokens, Some(TokenCount::new(11)));
    assert_eq!(compacted.compaction_output_tokens, None);

    let mut cbor = Vec::new();
    ciborium::into_writer(&legacy_alias, &mut cbor).expect("encode legacy CBOR alias");
    let from_cbor: AgentCompacted =
        ciborium::from_reader(cbor.as_slice()).expect("ignore legacy CBOR alias");
    assert_eq!(from_cbor, compacted);
}

/// Terminal provider failure categories have stable snake-case wire values,
/// while old response frames without the additive field remain decodable.
#[test]
fn provider_failure_kind_wire_contract_is_backward_compatible() {
    for (kind, wire) in [
        (
            ProviderFailureKind::RepetitionDetected,
            "repetition_detected",
        ),
        (
            ProviderFailureKind::LocalSummaryUnusable,
            "local_summary_unusable",
        ),
        (
            ProviderFailureKind::TransientCompactionExhausted,
            "transient_compaction_exhausted",
        ),
    ] {
        let value = serde_json::to_value(kind).expect("JSON");
        assert_eq!(value, serde_json::json!(wire));
        assert_eq!(
            serde_json::from_value::<ProviderFailureKind>(value).expect("decode"),
            kind
        );
        let mut bytes = Vec::new();
        ciborium::into_writer(&kind, &mut bytes).expect("CBOR");
        assert_eq!(
            ciborium::from_reader::<ProviderFailureKind, _>(bytes.as_slice()).expect("decode CBOR"),
            kind
        );
    }
    assert_eq!(
        serde_json::to_value(ProviderFailureKind::ContextWindowExceeded).expect("serialize"),
        serde_json::json!("context_window_exceeded")
    );
    assert_eq!(
        serde_json::to_value(ProviderFailureKind::RequestRejected).expect("serialize"),
        serde_json::json!("request_rejected")
    );

    let mut value = serde_json::to_value(ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,

        agent_prompt_id: test_agent_prompt_id("sp-wire"),
        agent_id: agent_id("engineer_abcd1234"),
        output_items: Vec::new(),
        stop_reason: ProviderStopReason::Error,
        error: Some("bounded detail".to_owned()),
        failure_kind: Some(ProviderFailureKind::ContextWindowExceeded),
        context_limit_telemetry: None,
        interrupted_retry: false,
        accepted_trailer_text: Vec::new(),
        full_tool_call_displays: Vec::new(),
        streamed_tool_items: Vec::new(),
        final_status_disposition: FinalStatusDisposition::Accepted,
        recovery_disposition: ContextRecoveryDisposition::None,
        output_length_disposition: OutputLengthDisposition::None,
        originator: PromptOriginator::User,
        usage: None,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
    })
    .expect("serialize response");
    assert_eq!(
        value.get("failure_kind"),
        Some(&serde_json::json!("context_window_exceeded"))
    );
    value
        .as_object_mut()
        .expect("response object")
        .remove("failure_kind");
    let legacy: ProviderResponseFinished =
        serde_json::from_value(value.clone()).expect("decode legacy response");
    assert_eq!(legacy.failure_kind, None);
    assert!(value.get("failure_kind").is_none());
    let mut none_response = legacy;
    none_response.failure_kind = None;
    let none_value = serde_json::to_value(none_response).expect("serialize response without kind");
    assert!(
        none_value.get("failure_kind").is_none(),
        "None must preserve the legacy omitted wire shape"
    );
}

/// Safe error categories must remain optional for old payloads and ignorable by
/// older receivers; future values must not fail JSON or CBOR terminal decoding.
#[test]
fn provider_error_category_wire_contract_degrades_safely() {
    #[derive(serde::Deserialize)]
    struct OldTerminal {
        /// Original display field, unrelated to the new safe category.
        error: Option<String>,
        /// Original authority-bearing category, kept independent.
        failure_kind: Option<ProviderFailureKind>,
    }

    let mut response = representative_events()
        .into_iter()
        .find_map(|event| match event {
            Event::ProviderResponseFinished(response) => Some(response),
            _ => None,
        })
        .expect("representative terminal");
    response.error = Some("private provider prose".to_owned());
    response.failure_kind = None;
    response.error_category = Some(ProviderErrorCategory::Transport);
    let report = ProviderResponseFinishedReport::from(response.clone());
    assert_eq!(
        report
            .clone()
            .into_canonical(FinalStatusDisposition::Accepted)
            .error_category,
        response.error_category
    );
    let mut wire = serde_json::to_value(report).expect("report JSON");
    assert_eq!(wire["error_category"], serde_json::json!("transport"));
    let old: OldTerminal = serde_json::from_value(wire.clone()).expect("old receiver");
    assert_eq!(old.error, response.error);
    assert_eq!(old.failure_kind, None);

    for category in [None, Some(serde_json::json!("future_category"))] {
        if let Some(category) = category {
            wire["error_category"] = category;
        } else {
            wire.as_object_mut()
                .expect("object")
                .remove("error_category");
        }
        let expected = wire
            .get("error_category")
            .map(|_| ProviderErrorCategory::Unknown);
        let from_json: ProviderResponseFinishedReport =
            serde_json::from_value(wire.clone()).expect("degraded JSON report");
        let mut cbor = Vec::new();
        ciborium::into_writer(&wire, &mut cbor).expect("encode CBOR report");
        let from_cbor: ProviderResponseFinishedReport =
            ciborium::from_reader(cbor.as_slice()).expect("degraded CBOR report");
        assert_eq!(from_json.error_category, expected);
        assert_eq!(from_cbor.error_category, expected);
        let canonical = from_cbor.into_canonical(FinalStatusDisposition::Accepted);
        let canonical_wire = serde_json::to_value(&canonical).expect("canonical JSON");
        assert_eq!(canonical.error_category, expected);
        assert_eq!(
            serde_json::from_value::<ProviderResponseFinished>(canonical_wire)
                .expect("canonical roundtrip")
                .error_category,
            expected
        );
    }
    response.error_category = None;
    assert!(
        serde_json::to_value(response)
            .expect("omitted category")
            .get("error_category")
            .is_none()
    );

    for (category, wire, detail) in [
        (
            ProviderErrorCategory::Transport,
            "transport",
            "transport/network failure",
        ),
        (
            ProviderErrorCategory::Timeout,
            "timeout",
            "request timed out",
        ),
        (
            ProviderErrorCategory::Authentication,
            "authentication",
            "authentication/authorization failure",
        ),
        (
            ProviderErrorCategory::InvalidResponse,
            "invalid_response",
            "invalid provider response",
        ),
        (
            ProviderErrorCategory::RequestRejected,
            "request_rejected",
            "provider rejected the request",
        ),
        (
            ProviderErrorCategory::Unknown,
            "unknown",
            "unclassified provider failure",
        ),
    ] {
        assert_eq!(serde_json::to_value(category).expect("category JSON"), wire);
        assert_eq!(category.description(), detail);
    }
}

/// Durable reasons must retain distinct human-facing diagnostics, including
/// interrupted, canceled, capacity, and logical-output failures.
#[test]
fn standalone_failure_reason_descriptions_are_informative() {
    use StandaloneCompactionFailureReason as Reason;
    for (reason, detail) in [
        (Reason::ProviderError, "provider error"),
        (Reason::InvalidWindow, "invalid compaction output"),
        (Reason::OutputLengthExceeded, "summary output limit reached"),
        (Reason::RouteFailed, "provider route unavailable"),
        (Reason::Cancelled, "cancelled"),
        (Reason::StaleBranch, "transcript branch changed"),
        (Reason::Interrupted, "interrupted before completion"),
        (Reason::PrefixTooLarge, "compaction prefix too large"),
        (
            Reason::ContextWindowExceeded,
            "provider context window exceeded",
        ),
        (Reason::ContextIrreducible, "no smaller compaction prefix"),
    ] {
        assert_eq!(reason.description(), detail);
    }
}

/// Canonical completion authority must survive both codecs, while historical
/// records without it fail decoding and raw reports cannot carry that
/// authority.
#[test]
fn canonical_final_status_is_required_and_not_provider_report_authority() {
    let mut response = representative_events()
        .into_iter()
        .find_map(|event| match event {
            Event::ProviderResponseFinished(response) => Some(response),
            _ => None,
        })
        .expect("representative canonical response");
    for disposition in [
        FinalStatusDisposition::Accepted,
        FinalStatusDisposition::Challenged,
    ] {
        response.final_status_disposition = disposition;
        let event = Event::ProviderResponseFinished(response.clone());
        let value = serde_json::to_value(&event).expect("encode canonical JSON");
        assert_eq!(
            serde_json::from_value::<Event>(value.clone()).expect("decode canonical JSON"),
            event
        );
        let mut cbor = Vec::new();
        ciborium::into_writer(&event, &mut cbor).expect("encode canonical CBOR");
        assert_eq!(
            ciborium::from_reader::<Event, _>(cbor.as_slice()).expect("decode canonical CBOR"),
            event
        );

        let mut legacy = value;
        legacy["payload"]
            .as_object_mut()
            .expect("canonical payload object")
            .remove("final_status_disposition");
        let error = serde_json::from_value::<Event>(legacy.clone()).expect_err("reject old JSON");
        assert!(error.to_string().contains("final_status_disposition"));
        cbor.clear();
        ciborium::into_writer(&legacy, &mut cbor).expect("encode old CBOR shape");
        let error =
            ciborium::from_reader::<Event, _>(cbor.as_slice()).expect_err("reject old CBOR");
        assert!(error.to_string().contains("final_status_disposition"));

        legacy["event"] = serde_json::json!("provider.response_finished_reported");
        // A provider-supplied spelling is ignored rather than promoted to
        // harness authority; reserialization drops it.
        legacy["payload"]["final_status_disposition"] = serde_json::json!("challenged");
        let Event::ProviderResponseFinishedReported(report) =
            serde_json::from_value::<Event>(legacy).expect("decode provider report")
        else {
            panic!("expected report");
        };
        assert!(
            serde_json::to_value(&report)
                .expect("encode provider report")
                .get("final_status_disposition")
                .is_none()
        );
        assert_eq!(
            report
                .into_canonical(FinalStatusDisposition::Accepted)
                .final_status_disposition,
            FinalStatusDisposition::Accepted
        );
    }
}

/// Provider-watch wire states must round-trip with one tagged phase shape and
/// reject option-soup payloads that could contradict the selected phase.
#[test]
fn agent_watch_provider_state_wire_contract_enforces_phase_invariants() {
    for (category, label) in [
        (AgentWatchProviderCategory::Transport, "transport"),
        (AgentWatchProviderCategory::Overload, "overload"),
        (AgentWatchProviderCategory::Throttle, "throttle"),
        (AgentWatchProviderCategory::UsageWindow, "usage_window"),
        (AgentWatchProviderCategory::Account, "account"),
        (AgentWatchProviderCategory::Auth, "auth"),
        (AgentWatchProviderCategory::Unknown, "unknown"),
        (AgentWatchProviderCategory::ContextWindow, "context_window"),
        (AgentWatchProviderCategory::Compaction, "compaction"),
    ] {
        assert_eq!(category.as_str(), label);
        assert_eq!(
            serde_json::to_value(category).expect("category JSON"),
            label
        );
    }
    let states = [
        AgentWatchProviderState::Retrying {
            category: AgentWatchProviderCategory::Throttle,
            attempt: u32::MAX,
            next_retry_delay_secs: u32::MAX,
        },
        AgentWatchProviderState::RecoveringContext { attempt: 7 },
        AgentWatchProviderState::Blocked {
            category: AgentWatchProviderCategory::Compaction,
        },
        AgentWatchProviderState::DispatchUncertain {
            category: AgentWatchProviderCategory::Transport,
        },
        AgentWatchProviderState::TerminalError {
            failure_kind: ProviderFailureKind::ContextWindowExceeded,
            attempt: 9,
        },
    ];

    for state in states {
        let json = serde_json::to_value(&state).expect("serialize state as JSON");
        assert_eq!(
            json["phase"],
            serde_json::Value::String(state.phase_str().to_owned())
        );
        assert_eq!(
            serde_json::from_value::<AgentWatchProviderState>(json).expect("decode JSON state"),
            state
        );
        let mut cbor = Vec::new();
        ciborium::into_writer(&state, &mut cbor).expect("serialize state as CBOR");
        assert_eq!(
            ciborium::from_reader::<AgentWatchProviderState, _>(cbor.as_slice())
                .expect("decode CBOR state"),
            state
        );
    }

    for malformed in [
        serde_json::json!({"phase":"retrying","attempt":1,"next_retry_delay_secs":2}),
        serde_json::json!({"phase":"terminal_error","attempt":1}),
        serde_json::json!({
            "phase":"recovering_context",
            "attempt":1,
            "category":"unknown"
        }),
        serde_json::json!({
            "phase":"blocked",
            "category":"transport",
            "failure_kind":"unknown"
        }),
    ] {
        assert!(
            serde_json::from_value::<AgentWatchProviderState>(malformed).is_err(),
            "contradictory or incomplete tagged state must be rejected"
        );
    }

    let notification = AgentWatchProviderStatusNotification {
        session_id: test_session_id("session-wire"),
        subscription_id: "watch-wire".to_owned(),
        turn_generation: crate::AgentOuterTurnGeneration::from_raw(4),
        agent_prompt_id: test_agent_prompt_id("sp-wire"),
        state: AgentWatchProviderState::Retrying {
            category: AgentWatchProviderCategory::Throttle,
            attempt: 5,
            next_retry_delay_secs: 6,
        },
        initial: false,
    };
    let mut notification_json =
        serde_json::to_value(&notification).expect("serialize notification");
    assert_eq!(notification_json["state"]["phase"], "retrying");
    assert!(
        notification_json.get("phase").is_none(),
        "state discriminator stays nested so additive envelope fields remain compatible"
    );
    notification_json["future_envelope_field"] = serde_json::json!("ignored");
    assert_eq!(
        serde_json::from_value::<AgentWatchProviderStatusNotification>(notification_json.clone())
            .expect("unknown envelope field is additive"),
        notification
    );
    notification_json["state"]["future_state_field"] = serde_json::json!(true);
    assert!(
        serde_json::from_value::<AgentWatchProviderStatusNotification>(notification_json).is_err(),
        "unknown state fields remain fail-closed"
    );
    let mut notification_cbor = Vec::new();
    ciborium::into_writer(&notification, &mut notification_cbor)
        .expect("serialize notification CBOR");
    assert_eq!(
        ciborium::from_reader::<AgentWatchProviderStatusNotification, _>(
            notification_cbor.as_slice()
        )
        .expect("decode notification CBOR"),
        notification
    );
}

/// Standalone-compaction triggers, recovery fields, and provider attempt must
/// preserve literal wire tags, attempt-one omission/default, non-default JSON
/// and CBOR round trips, and durable correlation.
#[test]
fn standalone_compaction_and_context_recovery_wire_contract() {
    fn cbor_event(event: &Event) -> ciborium::value::Value {
        let mut bytes = Vec::new();
        ciborium::into_writer(event, &mut bytes).expect("encode event CBOR");
        ciborium::from_reader(bytes.as_slice()).expect("decode CBOR value")
    }

    fn set_cbor_text_field(
        value: &mut ciborium::value::Value,
        field: &str,
        replacement: &str,
    ) -> bool {
        match value {
            path_ciborium_value::Value::Map(entries) => {
                for (key, value) in entries.iter_mut() {
                    if matches!(key, ciborium::value::Value::Text(text) if text == field) {
                        *value = path_ciborium_value::Value::Text(replacement.to_owned());
                        return true;
                    }
                    if set_cbor_text_field(value, field, replacement) {
                        return true;
                    }
                }
                false
            }
            path_ciborium_value::Value::Array(values) => values
                .iter_mut()
                .any(|value| set_cbor_text_field(value, field, replacement)),
            _ => false,
        }
    }

    fn remove_cbor_field(value: &mut ciborium::value::Value, field: &str) -> bool {
        match value {
            path_ciborium_value::Value::Map(entries) => {
                let original_len = entries.len();
                entries.retain(
                    |(key, _)| !matches!(key, ciborium::value::Value::Text(text) if text == field),
                );
                let removed = entries.len() != original_len;
                removed
                    || entries
                        .iter_mut()
                        .any(|(_, value)| remove_cbor_field(value, field))
            }
            path_ciborium_value::Value::Array(values) => values
                .iter_mut()
                .any(|value| remove_cbor_field(value, field)),
            _ => false,
        }
    }

    fn decode_cbor_event(value: &ciborium::value::Value) -> Event {
        let mut bytes = Vec::new();
        ciborium::into_writer(value, &mut bytes).expect("encode modified CBOR");
        ciborium::from_reader(bytes.as_slice()).expect("decode modified event")
    }

    let mut started = AgentStandaloneCompactionStarted {
        agent_id: AgentId::parse("wire-agent").expect("agent id"),
        transaction_id: CompactionTransactionId::parse("ct-wire").expect("transaction id"),
        compact_prompt_id: test_agent_prompt_id("ap-compact"),
        cut: AgentHead::Root,
        resume_through: Some(AgentHead::Root),
        model: "provider/model".into(),
        operation: PromptOperation::StandaloneCompaction,
        originator: PromptOriginator::User,
        supersedes: None,
        trigger: StandaloneCompactionTrigger::Manual,
    };
    let mut missing_trigger = serde_json::to_value(&started).expect("encode manual start");
    missing_trigger
        .as_object_mut()
        .expect("start object")
        .remove("trigger");
    assert!(
        serde_json::from_value::<AgentStandaloneCompactionStarted>(missing_trigger).is_err(),
        "JSON start without explicit trigger must reject"
    );

    started.trigger = StandaloneCompactionTrigger::ReactiveContextOverflow {
        failed_agent_prompt_id: test_agent_prompt_id("ap-overflow"),
    };
    let encoded = serde_json::to_value(&started).expect("encode reactive start");
    assert_eq!(
        serde_json::from_value::<AgentStandaloneCompactionStarted>(encoded)
            .expect("decode reactive start"),
        started
    );
    let mut started_cbor = Vec::new();
    ciborium::into_writer(&started, &mut started_cbor).expect("encode reactive start CBOR");
    assert_eq!(
        ciborium::from_reader::<AgentStandaloneCompactionStarted, _>(started_cbor.as_slice())
            .expect("decode reactive start CBOR"),
        started
    );
    let manual_event = Event::AgentStandaloneCompactionStarted(AgentStandaloneCompactionStarted {
        trigger: StandaloneCompactionTrigger::Manual,
        ..started.clone()
    });
    let mut additive_manual =
        serde_json::to_value(&manual_event).expect("encode additive manual start");
    additive_manual["payload"]["trigger"]["future_field"] = serde_json::json!("ignored");
    assert_eq!(
        serde_json::from_value::<Event>(additive_manual.clone())
            .expect("unrelated JSON trigger fields remain additive"),
        manual_event
    );
    let mut additive_manual_cbor = Vec::new();
    ciborium::into_writer(&additive_manual, &mut additive_manual_cbor)
        .expect("encode additive manual CBOR");
    assert_eq!(
        ciborium::from_reader::<Event, _>(additive_manual_cbor.as_slice())
            .expect("unrelated CBOR trigger fields remain additive"),
        manual_event
    );
    let mut missing_trigger_cbor = cbor_event(&manual_event);
    assert!(remove_cbor_field(&mut missing_trigger_cbor, "trigger"));
    let mut missing_trigger_bytes = Vec::new();
    ciborium::into_writer(&missing_trigger_cbor, &mut missing_trigger_bytes)
        .expect("encode modified CBOR");
    assert!(
        ciborium::from_reader::<Event, _>(missing_trigger_bytes.as_slice()).is_err(),
        "CBOR start without explicit trigger must reject"
    );
    for obsolete_kind in ["automatic_threshold", "automatic_continuation"] {
        let mut obsolete_json = serde_json::to_value(&manual_event).expect("encode manual start");
        obsolete_json["payload"]["trigger"] = serde_json::json!({"kind": obsolete_kind});
        assert!(
            serde_json::from_value::<Event>(obsolete_json).is_err(),
            "obsolete JSON trigger {obsolete_kind} must reject"
        );

        let mut obsolete_cbor = cbor_event(&manual_event);
        assert!(set_cbor_text_field(
            &mut obsolete_cbor,
            "kind",
            obsolete_kind
        ));
        let mut obsolete_bytes = Vec::new();
        ciborium::into_writer(&obsolete_cbor, &mut obsolete_bytes)
            .expect("encode obsolete trigger CBOR");
        assert!(
            ciborium::from_reader::<Event, _>(obsolete_bytes.as_slice()).is_err(),
            "obsolete CBOR trigger {obsolete_kind} must reject"
        );
    }
    let mut obsolete_preflight = serde_json::to_value(&manual_event).expect("encode manual start");
    obsolete_preflight["payload"]["trigger"] = serde_json::json!({
        "kind": "automatic_preflight_failure",
        "previous_transaction_id": "ct-obsolete-preflight-owner",
        "reason": "prefix_too_large"
    });
    assert!(
        serde_json::from_value::<Event>(obsolete_preflight.clone()).is_err(),
        "obsolete JSON preflight predecessor correlation must reject"
    );
    let mut obsolete_preflight_cbor = Vec::new();
    ciborium::into_writer(&obsolete_preflight, &mut obsolete_preflight_cbor)
        .expect("encode obsolete preflight CBOR");
    assert!(
        ciborium::from_reader::<Event, _>(obsolete_preflight_cbor.as_slice()).is_err(),
        "obsolete CBOR preflight predecessor correlation must reject"
    );

    let checkpoint = AgentInferenceDispatchStarted {
        agent_id: started.agent_id.clone(),
        transaction_id: None,
        agent_prompt_id: test_agent_prompt_id("ap-inference"),
        through: AgentHead::Root,
        model: "provider/model".into(),
        operation: PromptOperation::Inference,
        activation_cut: AgentHead::Root,
        output_length_continuation: None,
    };
    let checkpoint_json = serde_json::to_value(&checkpoint).expect("encode checkpoint");
    assert_eq!(
        serde_json::from_value::<AgentInferenceDispatchStarted>(checkpoint_json)
            .expect("decode checkpoint"),
        checkpoint
    );
    for field in ["model", "operation", "activation_cut"] {
        let mut incomplete = serde_json::to_value(&checkpoint).expect("encode checkpoint");
        incomplete
            .as_object_mut()
            .expect("checkpoint object")
            .remove(field);
        assert!(
            serde_json::from_value::<AgentInferenceDispatchStarted>(incomplete).is_err(),
            "JSON checkpoint without {field} must reject"
        );
    }
    let mut checkpoint_cbor = Vec::new();
    ciborium::into_writer(&checkpoint, &mut checkpoint_cbor).expect("encode checkpoint CBOR");
    assert_eq!(
        ciborium::from_reader::<AgentInferenceDispatchStarted, _>(checkpoint_cbor.as_slice())
            .expect("decode checkpoint CBOR"),
        checkpoint
    );
    let checkpoint_event = Event::AgentInferenceDispatchStarted(checkpoint.clone());
    assert_eq!(
        decode_cbor_event(&cbor_event(&checkpoint_event)),
        checkpoint_event
    );
    for field in ["model", "operation", "activation_cut"] {
        let mut incomplete = cbor_event(&checkpoint_event);
        assert!(remove_cbor_field(&mut incomplete, field));
        let mut bytes = Vec::new();
        ciborium::into_writer(&incomplete, &mut bytes).expect("encode incomplete checkpoint CBOR");
        assert!(
            ciborium::from_reader::<Event, _>(bytes.as_slice()).is_err(),
            "CBOR checkpoint without {field} must reject"
        );
    }

    let boundary = AgentCompacted {
        effectiveness: None,
        compaction_input_bytes: None,
        agent_id: started.agent_id.clone(),
        transaction_id: started.transaction_id.clone(),
        compact_prompt_id: started.compact_prompt_id.clone(),
        model: started.model.clone(),
        operation: started.operation,
        cut: started.cut,
        suffix_end: started.cut,
        replacement_window: vec![user_text_item("summary")],
        original_input_tokens: None,
        compaction_output_tokens: None,
    };
    assert_eq!(
        serde_json::from_value::<AgentCompacted>(
            serde_json::to_value(&boundary).expect("encode boundary")
        )
        .expect("decode boundary"),
        boundary
    );
    let boundary_event = Event::AgentCompacted(boundary.clone());
    assert_eq!(
        decode_cbor_event(&cbor_event(&boundary_event)),
        boundary_event
    );
    // Optional observations preserve old journals and have no enum coupling:
    // older19.x readers ignore an extra map member, newer readers default it.
    let mut measured = boundary.clone();
    measured.effectiveness = Some(crate::CompactionEffectiveness {
        estimator: "future-estimator-v2".to_owned(),
        prefix_before: Some(crate::TokenCount::new(100)),
        total_before: None,
        replacement_after: Some(crate::TokenCount::new(0)),
        total_after: None,
    });
    let measured_event = Event::AgentCompacted(measured.clone());
    assert_eq!(
        decode_cbor_event(&cbor_event(&measured_event)),
        measured_event
    );
    let mut measured_json = serde_json::to_value(&measured).expect("encode estimates");
    assert_eq!(
        serde_json::from_value::<AgentCompacted>(measured_json.clone()).expect("decode estimates"),
        measured
    );
    measured_json
        .as_object_mut()
        .expect("boundary object")
        .remove("effectiveness");
    assert_eq!(
        serde_json::from_value::<AgentCompacted>(measured_json).expect("decode old boundary"),
        boundary
    );
    for field in [
        "transaction_id",
        "compact_prompt_id",
        "model",
        "operation",
        "cut",
        "suffix_end",
    ] {
        let mut incomplete = serde_json::to_value(&boundary).expect("encode boundary");
        incomplete
            .as_object_mut()
            .expect("boundary object")
            .remove(field);
        assert!(
            serde_json::from_value::<AgentCompacted>(incomplete).is_err(),
            "JSON boundary without {field} must reject"
        );

        let mut incomplete = cbor_event(&boundary_event);
        assert!(remove_cbor_field(&mut incomplete, field));
        let mut bytes = Vec::new();
        ciborium::into_writer(&incomplete, &mut bytes).expect("encode incomplete boundary CBOR");
        assert!(
            ciborium::from_reader::<Event, _>(bytes.as_slice()).is_err(),
            "CBOR boundary without {field} must reject"
        );
    }

    let mut response = ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,

        agent_prompt_id: checkpoint.agent_prompt_id,
        agent_id: started.agent_id,
        output_items: Vec::new(),
        stop_reason: ProviderStopReason::Error,
        error: Some("safe error".to_owned()),
        failure_kind: Some(ProviderFailureKind::ContextWindowExceeded),
        context_limit_telemetry: None,
        interrupted_retry: false,
        accepted_trailer_text: Vec::new(),
        full_tool_call_displays: Vec::new(),
        streamed_tool_items: Vec::new(),
        final_status_disposition: FinalStatusDisposition::Accepted,
        recovery_disposition: ContextRecoveryDisposition::None,
        output_length_disposition: OutputLengthDisposition::None,
        originator: PromptOriginator::User,
        usage: None,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
    };
    let none_json = serde_json::to_value(&response).expect("encode no-disposition response");
    assert!(none_json.get("recovery_disposition").is_none());
    assert!(none_json.get("output_length_disposition").is_none());
    assert!(none_json.get("provider_attempt").is_none());
    assert_eq!(
        serde_json::from_value::<ProviderResponseFinished>(none_json)
            .expect("omitted disposition defaults"),
        response
    );
    response.provider_attempt = ProviderAttempt::new(7).expect("nonzero attempt");
    let attempted_json = serde_json::to_value(&response).expect("encode provider attempt");
    assert_eq!(attempted_json["provider_attempt"], 7);
    assert_eq!(
        serde_json::from_value::<ProviderResponseFinished>(attempted_json)
            .expect("non-default provider attempt round trip")
            .provider_attempt
            .get(),
        7
    );
    let mut attempted_cbor = Vec::new();
    ciborium::into_writer(&response, &mut attempted_cbor).expect("encode provider attempt CBOR");
    assert_eq!(
        ciborium::from_reader::<ProviderResponseFinished, _>(attempted_cbor.as_slice())
            .expect("decode provider attempt CBOR")
            .provider_attempt
            .get(),
        7
    );
    let mut zero_attempt = serde_json::to_value(&response).expect("encode zero mutation");
    zero_attempt["provider_attempt"] = serde_json::json!(0);
    assert!(
        serde_json::from_value::<ProviderResponseFinished>(zero_attempt).is_err(),
        "zero is not a finite provider attempt"
    );
    response.provider_attempt = ProviderAttempt::ONE;
    response.output_length_disposition = OutputLengthDisposition::ContinuationPlanned {
        outer_turn_id: AgentOuterTurnId::parse("ot-ap-a-1").expect("outer turn id"),
        successor_agent_prompt_id: test_agent_prompt_id("ap-a-2"),
        ordinal: 1,
        limit: 1,
    };
    let output_length_json =
        serde_json::to_value(&response).expect("encode output-length disposition");
    assert_eq!(
        output_length_json["output_length_disposition"],
        serde_json::json!({
            "state": "continuation_planned",
            "outer_turn_id": "ot-ap-a-1",
            "successor_agent_prompt_id": "ap-a-2",
            "ordinal": 1,
            "limit": 1,
        })
    );
    response.output_length_disposition = OutputLengthDisposition::None;
    response.recovery_disposition = ContextRecoveryDisposition::ReactiveCompactionPlanned;
    let planned_json = serde_json::to_value(&response).expect("encode planned response");
    assert_eq!(
        planned_json["recovery_disposition"],
        "reactive_compaction_planned"
    );
    assert_eq!(
        serde_json::from_value::<ProviderResponseFinished>(planned_json)
            .expect("decode planned response"),
        response
    );
    let mut response_cbor = Vec::new();
    ciborium::into_writer(&response, &mut response_cbor).expect("encode planned response CBOR");
    assert_eq!(
        ciborium::from_reader::<ProviderResponseFinished, _>(response_cbor.as_slice())
            .expect("decode planned response CBOR"),
        response
    );
    let planned_event = Event::ProviderResponseFinished(response.clone());
    assert_eq!(
        decode_cbor_event(&cbor_event(&planned_event)),
        planned_event
    );
    let none_event = Event::ProviderResponseFinished(ProviderResponseFinished {
        automatic_compaction_decision: None,
        interrupted_retry: false,
        accepted_trailer_text: Vec::new(),
        full_tool_call_displays: Vec::new(),
        streamed_tool_items: Vec::new(),
        final_status_disposition: FinalStatusDisposition::Accepted,
        recovery_disposition: ContextRecoveryDisposition::None,
        output_length_disposition: OutputLengthDisposition::None,
        ..response
    });
    let none_cbor = cbor_event(&none_event);
    let mut disposition_probe = none_cbor.clone();
    assert!(
        !remove_cbor_field(&mut disposition_probe, "recovery_disposition"),
        "None disposition is omitted from the enclosing CBOR event"
    );
    assert_eq!(decode_cbor_event(&none_cbor), none_event);
    let mut legacy_response_cbor = cbor_event(&planned_event);
    assert!(remove_cbor_field(
        &mut legacy_response_cbor,
        "recovery_disposition"
    ));
    assert_eq!(decode_cbor_event(&legacy_response_cbor), none_event);
}
/// Streaming protocol readers reject a single oversized peer-controlled frame
/// before handing it to higher-level routing or activation queues.
#[test]
fn streaming_reader_rejects_oversized_protocol_message() {
    let message = HarnessInputMessage::ConfigError(ConfigError {
        message: "x".repeat(MAX_PROTOCOL_MESSAGE_BYTES as usize + 1),
    });
    let mut encoded = Vec::new();
    HarnessInputWriter::new(&mut encoded)
        .write_message(&message)
        .expect("encode oversized fixture");

    let error = HarnessInputReader::new(path_std_io::Cursor::new(encoded))
        .read_message()
        .expect_err("oversized frame must fail");
    assert!(error.to_string().contains("protocol message exceeds"));
}

/// The outer transport accepts an exact 32 MiB frame in either direction,
/// independently of smaller semantic producer and queue admission budgets.
#[test]
fn streaming_reader_accepts_exact_transport_boundary() {
    let limit = MAX_PROTOCOL_MESSAGE_BYTES as usize;
    let mut input = HarnessInputMessage::ConfigError(ConfigError {
        message: "x".repeat(limit),
    });
    let overhead = encode_harness_input_to_vec(&input)
        .expect("encode input fixture")
        .len()
        - limit;
    let HarnessInputMessage::ConfigError(error) = &mut input else {
        unreachable!()
    };
    error.message.truncate(limit - overhead);
    let bytes = encode_harness_input_to_vec(&input).expect("encode exact input boundary");
    assert_eq!(bytes.len(), limit);
    assert_eq!(
        HarnessInputReader::new(bytes.as_slice())
            .read_message()
            .expect("read exact input boundary"),
        Some(input)
    );

    let mut output = HarnessOutputMessage::Disconnect(Disconnect {
        reason: Some("x".repeat(limit)),
    });
    let overhead = encode_harness_output_to_vec(&output)
        .expect("encode output fixture")
        .len()
        - limit;
    let HarnessOutputMessage::Disconnect(disconnect) = &mut output else {
        unreachable!()
    };
    disconnect
        .reason
        .as_mut()
        .expect("present disconnect reason")
        .truncate(limit - overhead);
    let bytes = encode_harness_output_to_vec(&output).expect("encode exact output boundary");
    assert_eq!(bytes.len(), limit);
    assert_eq!(
        HarnessOutputReader::new(bytes.as_slice())
            .read_message()
            .expect("read exact output boundary"),
        Some(output)
    );
    assert_eq!(MAX_SEMANTIC_MESSAGE_BYTES, 16 * 1024 * 1024);
}

/// Locks the navigation request wire spelling, including explicit active-auto.
#[test]
fn agent_navigation_mode_request_round_trips_with_snake_case_actions() {
    for (action, spelling) in [
        (UiAgentNavigationModeAction::SetActive, "set_active"),
        (
            UiAgentNavigationModeAction::SetActiveAuto,
            "set_active_auto",
        ),
        (UiAgentNavigationModeAction::SetSuspended, "set_suspended"),
    ] {
        let event = Event::UiSetAgentNavigationMode(UiSetAgentNavigationMode {
            request_id: "navigation-1".to_owned(),
            session_id: test_session_id("session-1"),
            agent_id: AgentId::parse("agent-1").expect("valid agent id"),
            action,
        });
        let value = serde_json::to_value(&event).expect("serialize navigation request");
        assert_eq!(value["event"], "ui.set_agent_navigation_mode");
        assert_eq!(value["payload"]["action"], spelling);
        assert!(!event.defaults_to_persist());
        assert_eq!(
            serde_json::from_value::<Event>(value).expect("round trip"),
            event
        );
    }
}

/// Locks requester-result applied/rejection wire spellings and default
/// persistence.
#[test]
fn agent_navigation_mode_results_round_trip() {
    for outcome in [
        UiSetAgentNavigationModeOutcome::Applied,
        UiSetAgentNavigationModeOutcome::Rejected {
            reason: UiSetAgentNavigationModeRejection::StaleSession,
        },
        UiSetAgentNavigationModeOutcome::Rejected {
            reason: UiSetAgentNavigationModeRejection::AgentNotLoaded,
        },
    ] {
        let event = Event::UiSetAgentNavigationModeResult(UiSetAgentNavigationModeResult {
            request_id: "navigation-result".to_owned(),
            session_id: test_session_id("session-1"),
            agent_id: AgentId::parse("agent-1").expect("valid agent id"),
            outcome,
        });
        let value = serde_json::to_value(&event).expect("serialize result");
        assert_eq!(value["event"], "ui.set_agent_navigation_mode_result");
        assert!(!event.defaults_to_persist());
        assert_eq!(
            serde_json::from_value::<Event>(value).expect("round trip"),
            event
        );
    }
}

/// Builds a validated extension name used by this test module.
fn test_extension_name(value: impl AsRef<str>) -> crate::ExtensionName {
    crate::ExtensionName::parse(value.as_ref())
        .expect("test extension name must satisfy the identifier grammar")
}

/// Ensures relative role adjustments require positive wire amounts and saturate
/// at both endpoints for every ordered model-facing setting.
#[test]
fn role_setting_adjustments_are_positive_saturating_and_wire_safe() {
    use std::num::NonZeroU8;

    let increase = crate::UiRoleSettingAdjustment::Increase(NonZeroU8::new(99).expect("positive"));
    let decrease = crate::UiRoleSettingAdjustment::Decrease(NonZeroU8::new(99).expect("positive"));
    assert_eq!(
        crate::Verbosity::Low.adjust(decrease),
        crate::Verbosity::Low
    );
    assert_eq!(
        crate::Verbosity::High.adjust(increase),
        crate::Verbosity::High
    );
    assert_eq!(
        crate::ThinkingSummary::Off.adjust(decrease),
        crate::ThinkingSummary::Off
    );
    assert_eq!(
        crate::ThinkingSummary::Detailed.adjust(increase),
        crate::ThinkingSummary::Detailed
    );
    assert!(serde_json::from_str::<crate::UiRoleSettingAdjustment>(r#"{"Increase":0}"#).is_err());
    let action = crate::UiRoleUpdateAction::AdjustEffort {
        adjustment: crate::ReasoningIntensityDelta::new(250_000).expect("nonzero"),
    };
    assert_eq!(
        serde_json::from_value::<crate::UiRoleUpdateAction>(
            serde_json::to_value(&action).expect("serialize"),
        )
        .expect("deserialize"),
        action
    );
}

/// Proves Secret request and result diagnostics expose shape and lengths but
/// never credential payload bytes.
#[test]
fn extension_data_debug_redacts_secret_payload_bytes() {
    let request = crate::ExtensionDataRequest {
        request_id: "request-1".to_owned(),
        scope: crate::ExtensionDataScope::Secret,
        expected_session_id: None,
        op: crate::ExtensionDataRequestOp::CompareAndSwapFile {
            path: crate::ExtensionDataPath::new("credential.json"),
            expected_generation: "generation".to_owned(),
            contents: b"never-print-request".to_vec(),
        },
    };
    let result = crate::ExtensionDataResult {
        request_id: "request-1".to_owned(),
        result: crate::ExtensionDataResultPayload::Ok {
            value: crate::ExtensionDataValue::ReadFile {
                contents: b"never-print-result".to_vec(),
            },
        },
    };

    let debug = format!("{request:?} {result:?}");
    assert!(!debug.contains("never-print-request"));
    assert!(!debug.contains("never-print-result"));
    assert!(debug.contains("contents_len"));
}

/// Proves the dedicated capture frame round-trips opaque bytes without
/// becoming an event or exposing payload content or its ordinary numeric byte
/// representation through Debug.
#[test]
fn provider_capture_round_trips_with_redacted_debug() {
    let zstd = b"raw-sensitive-bytes".to_vec();
    let zstd_debug = format!("{zstd:?}");
    let message = crate::HarnessInputMessage::ProviderDebugCapture(crate::ProviderDebugCapture {
        session_id: crate::SessionId::parse("session").expect("session"),
        attribution: crate::ProviderCaptureAttribution::Prompt(
            crate::AgentPromptId::parse("prompt").expect("prompt"),
        ),
        class: crate::ProviderDebugCaptureClass::CompactHttpFailure,
        zstd,
    });
    let encoded = crate::encode_harness_input_to_vec(&message).expect("encode");
    let decoded = crate::decode_harness_input_from_slice(&encoded).expect("decode");
    assert_eq!(decoded, message);
    let debug = format!("{message:?}");
    assert!(debug.contains("zstd_len"));
    assert!(!debug.contains("raw-sensitive-bytes"));
    assert!(!debug.contains(&zstd_debug));
}

/// Ambient indicator declarations must remain transient and preserve the
/// bounded typed payload across the shared wire codec.
#[test]
fn agent_runtime_indicator_declaration_round_trips_transiently() {
    let event =
        crate::Event::AgentRuntimeIndicatorsDeclared(crate::AgentRuntimeIndicatorsDeclared {
            agent_id: crate::AgentId::parse("agent_1").expect("agent id"),
            indicators: vec![crate::AgentRuntimeIndicator::TimerScheduled],
        });

    assert_eq!(
        event.name(),
        crate::EventName::AGENT_RUNTIME_INDICATORS_DECLARED
    );
    assert!(!event.defaults_to_persist());
    let encoded = serde_json::to_vec(&event).expect("serialize");
    assert_eq!(
        serde_json::from_slice::<crate::Event>(&encoded).expect("deserialize"),
        event
    );
}

/// Output-length owner and every terminal outcome must retain their exact
/// non-default wire shape so cold recovery never loses continuation authority.
#[test]
fn output_length_continuation_wire_shapes_round_trip() {
    let source_agent_prompt_id = crate::AgentPromptId::parse("source").expect("prompt id");
    let owner = crate::OutputLengthContinuationOwner {
        outer_turn_id: crate::AgentOuterTurnId::for_prompt(&source_agent_prompt_id),
        source_agent_prompt_id,
        ordinal: 1,
    };
    let encoded_owner = serde_json::to_value(&owner).expect("serialize owner");
    assert_eq!(encoded_owner["ordinal"], 1);
    assert_eq!(
        serde_json::from_value::<crate::OutputLengthContinuationOwner>(encoded_owner)
            .expect("deserialize owner"),
        owner
    );
    let mut owner_cbor = Vec::new();
    ciborium::into_writer(&owner, &mut owner_cbor).expect("serialize owner CBOR");
    assert_eq!(
        ciborium::from_reader::<crate::OutputLengthContinuationOwner, _>(owner_cbor.as_slice())
            .expect("deserialize owner CBOR"),
        owner
    );

    for (outcome, spelling) in [
        (
            crate::OutputLengthContinuationOutcome::Completed,
            "completed",
        ),
        (
            crate::OutputLengthContinuationOutcome::Incomplete,
            "incomplete",
        ),
        (crate::OutputLengthContinuationOutcome::Failed, "failed"),
        (
            crate::OutputLengthContinuationOutcome::Cancelled,
            "cancelled",
        ),
    ] {
        let disposition = crate::OutputLengthDisposition::ContinuationTerminal {
            outer_turn_id: owner.outer_turn_id.clone(),
            source_agent_prompt_id: owner.source_agent_prompt_id.clone(),
            ordinal: 1,
            outcome,
            outer_turn_finish_owed: true,
        };
        let encoded = serde_json::to_value(&disposition).expect("serialize disposition");
        assert_eq!(encoded["state"], "continuation_terminal");
        assert_eq!(encoded["outcome"], spelling);
        assert_eq!(
            serde_json::from_value::<crate::OutputLengthDisposition>(encoded)
                .expect("deserialize disposition"),
            disposition
        );
        let mut encoded_cbor = Vec::new();
        ciborium::into_writer(&disposition, &mut encoded_cbor).expect("serialize disposition CBOR");
        assert_eq!(
            ciborium::from_reader::<crate::OutputLengthDisposition, _>(encoded_cbor.as_slice())
                .expect("deserialize disposition CBOR"),
            disposition
        );
    }

    let watch = crate::AgentWatchProviderState::TerminalIncomplete {
        category: crate::AgentWatchProviderCategory::OutputLength,
        attempt: 7,
    };
    let encoded_watch = serde_json::to_value(&watch).expect("serialize watch state");
    assert_eq!(encoded_watch["phase"], "terminal_incomplete");
    assert_eq!(encoded_watch["category"], "output_length");
    assert_eq!(encoded_watch["attempt"], 7);
    let mut watch_cbor = Vec::new();
    ciborium::into_writer(&watch, &mut watch_cbor).expect("serialize watch state CBOR");
    assert_eq!(
        ciborium::from_reader::<crate::AgentWatchProviderState, _>(watch_cbor.as_slice())
            .expect("deserialize watch state CBOR"),
        watch
    );
}
/// Additive progress fields round-trip independently while old compact activity
/// remains decodable and omits absent counts.
#[test]
fn compaction_activity_counts_are_optional() {
    for (current, total) in [
        (None, None),
        (Some(2), None),
        (None, Some(4)),
        (Some(2), Some(4)),
    ] {
        let update = ProviderResponseCompactionUpdate {
            status: ProviderResponseCompactionStatus::Started,
            current,
            total,
            original_input_tokens: None,
            compaction_output_tokens: None,
        };
        let json = serde_json::to_value(&update).expect("serialize activity");
        assert_eq!(json.get("current").is_some(), current.is_some());
        assert_eq!(json.get("total").is_some(), total.is_some());
        assert_eq!(
            serde_json::from_value::<ProviderResponseCompactionUpdate>(json)
                .expect("decode activity"),
            update
        );
        let mut bytes = Vec::new();
        ciborium::into_writer(&update, &mut bytes).expect("encode CBOR activity");
        assert_eq!(
            ciborium::from_reader::<ProviderResponseCompactionUpdate, _>(bytes.as_slice())
                .expect("decode CBOR activity"),
            update
        );
    }
    let old: ProviderResponseCompactionUpdate =
        serde_json::from_str(r#"{"status":"started"}"#).expect("old activity");
    assert_eq!((old.current, old.total), (None, None));
}
/// Saved-agent load control messages and every terminal outcome keep exact
/// wire spellings.
#[test]
fn saved_agent_load_wire_contract_is_exact() {
    let request = HarnessInputMessage::LoadSessionAgent(LoadSessionAgent {
        request_id: "request-1".to_owned(),
        session_id: test_session_id("session-1"),
        agent_id: agent_id("agent-1"),
    });
    assert_eq!(
        serde_json::to_value(&request).expect("serialize request"),
        serde_json::json!({
            "message": "load_session_agent",
            "payload": {
                "request_id": "request-1",
                "session_id": "session-1",
                "agent_id": "agent-1"
            }
        })
    );
    let outcomes = [
        LoadSessionAgentOutcome::Loaded,
        LoadSessionAgentOutcome::AlreadyLoaded,
        LoadSessionAgentOutcome::StaleSession,
        LoadSessionAgentOutcome::MembershipUnavailable,
        LoadSessionAgentOutcome::AgentNotFound,
        LoadSessionAgentOutcome::Busy,
        LoadSessionAgentOutcome::AgentUnavailable,
        LoadSessionAgentOutcome::JournalMissing,
        LoadSessionAgentOutcome::JournalLocked,
        LoadSessionAgentOutcome::AccessDenied,
        LoadSessionAgentOutcome::InvalidJournal,
        LoadSessionAgentOutcome::StorageUnavailable,
        LoadSessionAgentOutcome::UnsupportedAgent,
        LoadSessionAgentOutcome::Unsettled,
        LoadSessionAgentOutcome::RoleUnavailable,
        LoadSessionAgentOutcome::TransitionRejected,
        LoadSessionAgentOutcome::DiscoveryFailed,
    ];
    for outcome in outcomes {
        let response = HarnessOutputMessage::LoadSessionAgentResult(LoadSessionAgentResult {
            request: LoadSessionAgent {
                request_id: "request-1".to_owned(),
                session_id: test_session_id("session-1"),
                agent_id: agent_id("agent-1"),
            },
            outcome,
        });
        let value = serde_json::to_value(&response).expect("serialize response");
        assert_eq!(value["message"], "load_session_agent_result");
        assert_eq!(value["payload"]["outcome"], outcome.as_str());
        let decoded: HarnessOutputMessage =
            serde_json::from_value(value).expect("decode exact response");
        assert_eq!(decoded, response);
    }
    let decoded: HarnessInputMessage = serde_json::from_value(
        serde_json::to_value(request.clone()).expect("serialize exact request"),
    )
    .expect("decode exact request");
    assert_eq!(decoded, request);
}
