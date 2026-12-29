//! Rendering tests for committed canonical external-message facts.

use std::num::NonZeroU64;

use tau_proto::{
    CborValue, MessageDeleted, MessageDelivered, MessageEdited, MessageExtensionData,
    MessageFactId, MessageReactionAdded, MessageReactionRemoved, MessageSent,
};

use super::*;

/// Model suppression does not classify an equal-text raw fact as invalid or
/// hide it from the canonical UI/subscriber stream.
#[test]
fn equal_text_edit_remains_a_valid_visible_ui_fact() {
    let mut facts = representative_facts();
    let Event::MessageEdited(edit) = &mut facts[1] else {
        panic!("edit fixture");
    };
    edit.previous_text = Some(edit.text.clone());
    let projection = project_message_fact(&facts[1])
        .expect("message")
        .expect("valid");
    assert!(projection.item.is_none());
    let rendered = render(&facts[1], MessageFactTargetContext::Implied, true).expect("UI fact");
    assert!(rendered.contains("message edited"));
    assert!(rendered.contains("edited body"));
    assert!(!rendered.contains("Unprojectable"));
}

/// Named lanes replace opaque connection handles without posing as senders;
/// explicit participants still win, and flat handles keep the old fallback.
#[test]
fn delivered_connection_heading_precedence_preserves_canonical_fact() {
    let endpoint = "ed25519:0123456789abcdef0123456789abcdef/remote-agent";
    let named = Some("gccp/william/tau-nix-builds");
    for (display, connection, source, preposition, expected) in [
        (Some("Alice"), Some(7), named, "from", "Alice"),
        (
            None,
            Some(7),
            named,
            "received via",
            "!gccp/william/tau-nix-builds",
        ),
        (
            Some(" \t\n"),
            Some(7),
            named,
            "received via",
            "!gccp/william/tau-nix-builds",
        ),
        (None, Some(7), Some("gccp/conn-7"), "from", "connection:7"),
        (None, Some(7), None, "from", "connection:7"),
        (None, None, named, "from", endpoint),
        (Some(" \t\n"), None, None, "from", endpoint),
    ] {
        let mut event = representative_facts()
            .into_iter()
            .next()
            .expect("delivered fixture");
        let Event::MessageDelivered(fact) = &mut event else {
            unreachable!("first fixture is delivered")
        };
        fact.publisher_extension_id = MessagePublisherId::parse("gccp").expect("publisher fixture");
        fact.sender.stable_id = endpoint.to_owned();
        fact.sender.display_name = display.map(str::to_owned);
        fact.connection_id = connection.and_then(NonZeroU64::new);
        fact.source_locator = source.map(|source| source.parse().expect("route fixture"));
        let original = event.clone();
        for verbose in [false, true] {
            let heading = render(&event, MessageFactTargetContext::Implied, verbose)
                .expect("delivered heading");
            let is_route = preposition == "received via";
            let expected = if verbose || is_route {
                escape_quoted(expected)
            } else {
                compact_metadata(expected)
            };
            let publisher = if is_route { "" } else { "`gccp` " };
            assert!(
                heading.starts_with(&format!(
                    "External {publisher}message {preposition} \"{expected}\""
                )),
                "{heading}"
            );
            if connection.is_some() {
                assert!(!heading.contains(endpoint), "{heading}");
                assert!(!heading.contains("ed25519"), "{heading}");
            }
        }
        let recorded_at = tau_proto::UnixMicros::new(1_700_000_000_000_000);
        assert_eq!(
            render_delivery(tau_proto::EventDelivery::live(recorded_at, event.clone())),
            render_delivery(tau_proto::EventDelivery::replay(recorded_at, event.clone()))
        );
        assert_eq!(event, original);
    }
}

/// Build the six representative valid facts used to compare distinct UI
/// operations and live/replay-stable output.
fn representative_facts() -> [Event; 6] {
    let publisher = tau_proto::MessagePublisherId::parse("bridge-main")
        .expect("canonical publisher id must satisfy the identifier grammar");
    let agent = MessageAgentTarget::new("agent-1");
    let party = MessageParty {
        stable_id: "user-1".to_owned(),
        display_name: Some("Ali\u{202e}ce".to_owned()),
        sender_auth: None,
        sender_trust: None,
    };
    let conversation = Some(MessageConversation {
        stable_id: "conversation-1".to_owned(),
        display_name: Some("General".to_owned()),
        alias: None,
    });
    let reference = MessageFactRef {
        publisher_extension_id: tau_proto::RawMessagePublisherId::new("other-bridge"),
        message_id: MessageFactId::new("unknown-message"),
    };
    let mut delivered = MessageDelivered::new(
        publisher.clone(),
        agent.clone(),
        MessageFactId::new("delivered-1"),
        party.clone(),
        conversation.clone(),
        "hello\nworld",
    );
    delivered.extension_data =
        MessageExtensionData::new(CborValue::Text("opaque sentinel".to_owned()))
            .expect("bounded opaque fixture");
    [
        Event::MessageDelivered(delivered),
        Event::MessageEdited(MessageEdited::new(
            publisher.clone(),
            agent.clone(),
            reference.clone(),
            Some(party.clone()),
            conversation.clone(),
            "edited body",
        )),
        Event::MessageDeleted(MessageDeleted::new(
            publisher.clone(),
            agent.clone(),
            reference.clone(),
            Some(party.clone()),
            conversation.clone(),
        )),
        Event::MessageReactionAdded(MessageReactionAdded::new(
            publisher.clone(),
            agent.clone(),
            reference.clone(),
            Some(party.clone()),
            conversation.clone(),
            "👍",
        )),
        Event::MessageReactionRemoved(MessageReactionRemoved::new(
            publisher.clone(),
            agent.clone(),
            reference,
            Some(party.clone()),
            conversation.clone(),
            "👍",
        )),
        Event::MessageSent(MessageSent::new(
            publisher,
            agent,
            MessageFactId::new("sent-1"),
            Some(party),
            conversation,
            "sent body",
        )),
    ]
}

/// Apply the production chat delivery fold, which intentionally discards only
/// the live/replay marker before invoking the common event renderer.
fn render_delivery(delivery: tau_proto::EventDelivery) -> String {
    let (event, _replay, _recorded_at) = delivery.into_parts();
    render(&event, MessageFactTargetContext::Explicit, true).expect("message fact render")
}

/// Compact rendering suppresses all six facts' payloads while preserving their
/// directional metadata and leaving the canonical event unchanged.
#[test]
fn compact_facts_are_metadata_only() {
    for event in representative_facts() {
        let original = event.clone();
        let compact =
            render(&event, MessageFactTargetContext::Implied, false).expect("compact message fact");
        assert_eq!(compact.lines().count(), 1);
        assert!(compact.contains("`bridge-main`"));
        assert!(compact.contains(r#"Ali\u{202E}ce"#));
        assert!(compact.contains(" in General"));
        for payload in [
            "hello",
            "world",
            "edited body",
            "sent body",
            "👍",
            "opaque sentinel",
        ] {
            assert!(!compact.contains(payload), "{compact}");
        }
        assert_eq!(event, original);
    }
}

/// Missing readable labels must not expand long opaque identifiers into the
/// compact row; verbose rendering must still retain the original identity.
#[test]
fn compact_fallback_ids_are_visibly_abbreviated() {
    let mut event = representative_facts()
        .into_iter()
        .next()
        .expect("delivered fact");
    let Event::MessageDelivered(fact) = &mut event else {
        unreachable!()
    };
    let sender = format!("slack-sender:{}", "5d0d47cd".repeat(8));
    fact.sender.stable_id = sender.clone();
    fact.sender.display_name = None;
    let compact =
        render(&event, MessageFactTargetContext::Implied, false).expect("compact message fact");
    assert!(compact.contains("slack-sender:5d0d47cd5d…"), "{compact}");
    assert!(!compact.contains(&sender));
    assert!(
        render(&event, MessageFactTargetContext::Implied, true)
            .expect("verbose message fact")
            .contains(&sender)
    );
}

/// All six events use compact directional headings and immediate readable
/// content with byte-for-byte live/replay parity, while hiding superseded
/// stable metadata.
#[test]
fn six_facts_render_distinct_safe_live_and_replay_output() {
    let expected = [
        "External `bridge-main` message from \"Ali\\u{202E}ce\" in General for Tau target agent-1:\nhello\nworld",
        "External `bridge-main` message edited by \"Ali\\u{202E}ce\" in General for Tau target agent-1:\nedited body",
        "External `bridge-main` message deleted by \"Ali\\u{202E}ce\" in General for Tau target agent-1:",
        "External `bridge-main` reaction added by \"Ali\\u{202E}ce\" in General for Tau target agent-1:\n👍",
        "External `bridge-main` reaction removed by \"Ali\\u{202E}ce\" in General for Tau target agent-1:\n👍",
        "External `bridge-main` message sent to \"Ali\\u{202E}ce\" in General for Tau target agent-1:\nsent body",
    ];
    for (event, expected) in representative_facts().into_iter().zip(expected) {
        let recorded_at = tau_proto::UnixMicros::new(1_700_000_000_000_000);
        let live = render_delivery(tau_proto::EventDelivery::live(recorded_at, event.clone()));
        let replay = render_delivery(tau_proto::EventDelivery::replay(recorded_at, event));
        assert_eq!(live, replay);
        assert_eq!(live, expected);
        assert!(!live.contains("delivered-1"));
        assert!(!live.contains("sent-1"));
        assert!(!live.contains("unknown-message"));
        assert!(!live.contains("user-1"));
        assert!(!live.contains("conversation-1"));
        assert!(!live.contains("opaque sentinel"));
    }
}

/// The requested Slack-DM presentation remains the exact two-line primary
/// acceptance shape without field labels or opaque identifiers.
#[test]
fn delivered_message_matches_compact_primary_shape() {
    let delivered = Event::MessageDelivered(MessageDelivered::new(
        tau_proto::MessagePublisherId::parse("fedi-slack")
            .expect("canonical publisher id must satisfy the identifier grammar"),
        MessageAgentTarget::new("agent-1"),
        MessageFactId::new("slack-message:opaque"),
        MessageParty {
            stable_id: "slack-sender:opaque".to_owned(),
            display_name: Some("Dawid (dpc)".to_owned()),
            sender_auth: None,
            sender_trust: None,
        },
        Some(MessageConversation {
            stable_id: "D123".to_owned(),
            display_name: Some("dpc-dm".to_owned()),
            alias: None,
        }),
        "Can you see this?",
    ));

    assert_eq!(
        render(&delivered, MessageFactTargetContext::Implied, true).as_deref(),
        Some("External `fedi-slack` message from \"Dawid (dpc)\" in dpc-dm:\nCan you see this?")
    );
}

/// Presentation labels suppress opaque stable identifiers, while absent or
/// blank metadata falls back to stable party/conversation/reference values.
#[test]
fn presentation_values_prefer_useful_labels_with_stable_fallbacks() {
    let mut facts = representative_facts();
    let Event::MessageDelivered(delivered) = &mut facts[0] else {
        unreachable!("first fixture is delivered")
    };
    delivered.sender.display_name = Some(" \t".to_owned());
    let conversation = delivered
        .conversation
        .as_mut()
        .expect("delivered conversation");
    conversation.display_name = None;
    conversation.alias = Some("#friendly-route".to_owned());
    let delivered_rendered =
        render(&facts[0], MessageFactTargetContext::Implied, true).expect("delivered render");
    assert_eq!(
        delivered_rendered,
        "External `bridge-main` message from \"user-1\" in #friendly-route:\nhello\nworld"
    );
    assert!(!delivered_rendered.contains("conversation-1"));

    let Event::MessageEdited(edited) = &mut facts[1] else {
        unreachable!("second fixture is edited")
    };
    edited.actor = None;
    edited.conversation = None;
    assert_eq!(
        render(&facts[1], MessageFactTargetContext::Implied, true).as_deref(),
        Some(
            "External `bridge-main` message edited for message `other-bridge`/unknown-message:\nedited body"
        )
    );
}

/// Every fact kind uses stable participant and conversation identifiers when
/// its corresponding optional presentation values are unavailable.
#[test]
fn all_fact_kinds_use_stable_presentation_fallbacks() {
    for mut event in representative_facts() {
        match &mut event {
            Event::MessageDelivered(fact) => fact.sender.display_name = None,
            Event::MessageEdited(fact) => {
                fact.actor.as_mut().expect("edited actor").display_name = None;
            }
            Event::MessageDeleted(fact) => {
                fact.actor.as_mut().expect("deleted actor").display_name = None;
            }
            Event::MessageReactionAdded(fact) => {
                fact.actor.as_mut().expect("reaction actor").display_name = None;
            }
            Event::MessageReactionRemoved(fact) => {
                fact.actor.as_mut().expect("reaction actor").display_name = None;
            }
            Event::MessageSent(fact) => {
                fact.recipient
                    .as_mut()
                    .expect("sent recipient")
                    .display_name = None;
            }
            _ => unreachable!("fixtures contain only message facts"),
        }
        let conversation = match &mut event {
            Event::MessageDelivered(fact) => fact.conversation.as_mut(),
            Event::MessageEdited(fact) => fact.conversation.as_mut(),
            Event::MessageDeleted(fact) => fact.conversation.as_mut(),
            Event::MessageReactionAdded(fact) => fact.conversation.as_mut(),
            Event::MessageReactionRemoved(fact) => fact.conversation.as_mut(),
            Event::MessageSent(fact) => fact.conversation.as_mut(),
            _ => unreachable!("fixtures contain only message facts"),
        }
        .expect("fixture conversation");
        conversation.display_name = None;
        conversation.alias = None;

        let rendered =
            render(&event, MessageFactTargetContext::Implied, true).expect("message fact render");
        assert!(rendered.contains("\"user-1\""), "{rendered}");
        assert!(rendered.contains("in conversation-1"), "{rendered}");
        assert!(!rendered.contains("Ali"), "{rendered}");
        assert!(!rendered.contains("General"), "{rendered}");
    }
}

/// A universal-field failure produces only the stable event, publisher, and
/// categorical reason, identically for every delivery pass.
#[test]
fn invalid_fact_renders_deterministic_payload_free_diagnostic() {
    let mut delivered = representative_facts()
        .into_iter()
        .next()
        .expect("delivered fixture");
    let Event::MessageDelivered(fact) = &mut delivered else {
        unreachable!("fixture is delivered")
    };
    fact.agent_id = MessageAgentTarget::new("../invalid");
    fact.text = "secret body".to_owned();

    let expected = "Unprojectable message fact\nEvent: message.delivered\nPublisher: bridge-main\nReason: invalid_target";
    assert_eq!(
        render(&delivered, MessageFactTargetContext::Explicit, true).as_deref(),
        Some(expected)
    );
    assert_eq!(
        render(&delivered, MessageFactTargetContext::Implied, true).as_deref(),
        Some(expected)
    );
    assert!(!expected.contains("secret body"));
}

/// Valid target parsing is exposed separately so unavailable agents remain
/// normal globally visible facts rather than invalid diagnostics.
#[test]
fn target_parser_distinguishes_valid_and_invalid_claims() {
    let valid = representative_facts()
        .into_iter()
        .next()
        .expect("delivered fixture");
    assert_eq!(
        target_agent_id(&valid),
        Some(MessageFactTarget::Valid(
            AgentId::parse("agent-1").expect("valid agent id")
        ))
    );

    let mut invalid = valid;
    let Event::MessageDelivered(fact) = &mut invalid else {
        unreachable!("fixture is delivered")
    };
    fact.agent_id = MessageAgentTarget::new("");
    assert_eq!(target_agent_id(&invalid), Some(MessageFactTarget::Invalid));
    assert!(
        render(&invalid, MessageFactTargetContext::Explicit, true)
            .expect("invalid diagnostic")
            .contains("Reason: invalid_target")
    );
}

/// Heading metadata remains visibly escaped while bodies keep literal prose and
/// preserve line boundaries rather than using metadata-style escapes.
#[test]
fn untrusted_identifiers_and_text_render_safely() {
    let mut delimiter_text = representative_facts()
        .into_iter()
        .next()
        .expect("delivered fixture");
    let mut secondary_display = delimiter_text.clone();
    let Event::MessageDelivered(delimiter_fact) = &mut delimiter_text else {
        unreachable!("fixture is delivered")
    };
    delimiter_fact.sender.stable_id = "c1\" in forged".to_owned();
    delimiter_fact.sender.display_name = None;
    let Event::MessageDelivered(display_fact) = &mut secondary_display else {
        unreachable!("fixture is delivered")
    };
    display_fact.sender.stable_id = "opaque-c1".to_owned();
    display_fact.sender.display_name = Some("c1\" in forged".to_owned());

    let delimiter_rendered = render(&delimiter_text, MessageFactTargetContext::Explicit, true)
        .expect("delimiter-bearing fact");
    let display_rendered = render(&secondary_display, MessageFactTargetContext::Explicit, true)
        .expect("secondary-display fact");
    assert_eq!(delimiter_rendered, display_rendered);
    assert!(delimiter_rendered.contains(r#"from "c1\" in forged" in General"#));
    assert!(!display_rendered.contains("opaque-c1"));

    let mut literal_escape = delimiter_text.clone();
    let mut control_character = delimiter_text;
    let Event::MessageDelivered(literal_fact) = &mut literal_escape else {
        unreachable!("fixture is delivered")
    };
    literal_fact.text = r"\u{000A}".to_owned();
    let Event::MessageDelivered(control_fact) = &mut control_character else {
        unreachable!("fixture is delivered")
    };
    control_fact.text = "\n".to_owned();

    let literal_rendered = render(&literal_escape, MessageFactTargetContext::Explicit, true)
        .expect("literal escape fact");
    let control_rendered = render(&control_character, MessageFactTargetContext::Explicit, true)
        .expect("control-character fact");
    assert_ne!(literal_rendered, control_rendered);
    assert!(literal_rendered.contains(r"\u{000A}"));
    assert!(control_rendered.ends_with("\n\n"));
}

/// Reaction and heading fields remain metadata, so terminal-looking content
/// stays visibly escaped instead of receiving the lossy body sanitizer.
#[test]
fn reaction_metadata_retains_visible_control_escaping() {
    let mut reaction = representative_facts()
        .into_iter()
        .find(|event| matches!(event, Event::MessageReactionAdded(_)))
        .expect("reaction fixture");
    let Event::MessageReactionAdded(fact) = &mut reaction else {
        unreachable!("fixture filter selects a reaction")
    };
    fact.reaction = "\u{001B}[31m".to_owned();

    let rendered =
        render(&reaction, MessageFactTargetContext::Implied, true).expect("reaction fact render");
    assert!(rendered.ends_with(r"\u{001B}\[31m"));
}

/// Unicode presentation metadata stays visibly escaped while ordinary body
/// Unicode remains readable and does not inherit metadata-format escaping.
#[test]
fn unicode_display_and_body_render_compactly() {
    let mut delivered = representative_facts()
        .into_iter()
        .next()
        .expect("delivered fixture");
    let Event::MessageDelivered(fact) = &mut delivered else {
        unreachable!("fixture is delivered")
    };
    fact.sender.display_name = Some("Zoë 👩🏽‍💻".to_owned());
    let conversation = fact.conversation.as_mut().expect("conversation fixture");
    conversation.display_name = Some("研发-チーム".to_owned());
    fact.text = "Привет 🌍".to_owned();

    assert_eq!(
        render(&delivered, MessageFactTargetContext::Implied, true).as_deref(),
        Some(
            "External `bridge-main` message from \"Zoë 👩🏽\\u{200D}💻\" in 研发-チーム:\nПривет 🌍"
        )
    );
}

/// Terminal-body sanitation applies after live and replay delivery select the
/// same committed fact, so terminal controls cannot diverge by delivery mode.
#[test]
fn terminal_sanitized_body_has_live_replay_parity() {
    let mut delivered = representative_facts()
        .into_iter()
        .next()
        .expect("delivered fixture");
    let Event::MessageDelivered(fact) = &mut delivered else {
        unreachable!("first fixture is delivered")
    };
    fact.text = "first\tline\nred\u{001B}[31mtext\u{001B}[0m\u{202E}tail".to_owned();

    let recorded_at = tau_proto::UnixMicros::new(1_700_000_000_000_000);
    let live = render_delivery(tau_proto::EventDelivery::live(
        recorded_at,
        delivered.clone(),
    ));
    let replay = render_delivery(tau_proto::EventDelivery::replay(recorded_at, delivered));

    assert_eq!(live, replay);
    assert!(live.ends_with("first\tline\nredtext�tail"));
    assert!(!live.contains("[31m"));
    assert!(!live.contains('\u{001B}'));
}
