use std::collections::BTreeSet;
use std::num::NonZeroU64;
use std::time::Duration;

use super::*;
use crate::{
    CborValue, EXTENSION_NAME_MAX_BYTES, Event, HarnessInputMessage, MessageExtensionData,
    decode_harness_input_from_slice, encode_message_to_vec,
};

/// Build an unresolved edit so projection tests cannot accidentally rely on a
/// delivered body or any history resolver.
fn edit_fact(previous: Option<&str>, text: &str) -> MessageEdited {
    let mut fact = MessageEdited::new(
        MessagePublisherId::parse("bridge").expect("publisher"),
        MessageAgentTarget::new("agent"),
        MessageFactRef {
            publisher_extension_id: RawMessagePublisherId::new("bridge"),
            message_id: MessageFactId::new("unresolved"),
        },
        None,
        None,
        text,
    );
    fact.previous_text = previous.map(str::to_owned);
    fact
}

/// Extract the actual public projection rather than testing diff internals.
fn edit_notification(fact: &MessageEdited) -> String {
    let projection = project_message_fact(&Event::MessageEdited(fact.clone()))
        .expect("message")
        .expect("valid edit");
    assert_eq!(
        projection
            .item
            .as_ref()
            .expect("message projects a context item")
            .role,
        ContextRole::ToolData
    );
    assert!(projection.activates_model);
    let ContentPart::Text { text } = &projection
        .item
        .as_ref()
        .expect("message projects a context item")
        .content[0]
    else {
        panic!("text notification");
    };
    text.clone()
}

/// Canonical facts retain raw body bytes across persistence while their shared
/// projection adds framing; empty facts must retain their existing rejection.
#[test]
fn delivered_body_newlines_survive_cold_projection() {
    for body in ["", "body", "one\ntwo", "\nbody", "body\n", "\nbody\n", "\n"] {
        let fact = MessageDelivered::new(
            MessagePublisherId::parse("bridge").expect("publisher"),
            MessageAgentTarget::new("agent"),
            MessageFactId::new("m"),
            MessageParty {
                stable_id: "sender".into(),
                display_name: None,
                sender_auth: None,
                sender_trust: None,
            },
            None,
            body,
        );
        let event = Event::MessageDelivered(fact.clone());
        let wire = encode_message_to_vec(&event).expect("encode");
        let cold: Event = crate::decode_message_from_slice(&wire).expect("decode");
        if body.is_empty() {
            assert_eq!(
                project_message_fact(&cold),
                Some(Err(MessageProjectionFailure::EmptyText))
            );
            continue;
        }
        let live = project_message_fact(&event)
            .expect("live event is a message fact")
            .expect("live fact has a valid projection");
        let replay = project_message_fact(&cold)
            .expect("replayed event is a message fact")
            .expect("replayed fact has a valid projection");
        assert_eq!(live, replay);
        let ContentPart::Text { text } = &live
            .item
            .as_ref()
            .expect("live fact projects a context item")
            .content[0]
        else {
            panic!("text");
        };
        assert_eq!(
            text,
            &format!(
                "<message publisher=\"bridge\" message_ref=\"m\" sender_ref=\"sender\" content_trust=\"external\">\n{body}{}</message>",
                if body.ends_with('\n') { "" } else { "\n" }
            )
        );
        assert_eq!(fact.text, body);
    }
}

/// Reports preserve valid display text in stored facts without changing
/// provider context, and reject only the hint when it cannot be used.
#[test]
fn delivered_display_text_roundtrips_without_changing_agent_context() {
    let legacy = MessageDelivered::new(
        RawMessagePublisherId::new("bridge"),
        MessageAgentTarget::new("agent"),
        MessageFactId::new("message"),
        MessageParty {
            stable_id: "sender".into(),
            display_name: None,
            sender_auth: None,
            sender_trust: None,
        },
        None,
        "<machine_format>\nmodel body\n</machine_format>",
    );
    let publisher = MessagePublisherId::parse("bridge").expect("publisher");
    let baseline = Event::MessageDelivered(legacy.clone().with_publisher(publisher.clone()));
    let model_context = project_message_fact(&baseline);
    assert!(matches!(model_context, Some(Ok(_))));

    let display_text = "Human reply\n\nIn reply to:\nHuman parent";
    let oversized = "x".repeat(MESSAGE_TEXT_MAX_BYTES + 1);
    for (hint, retained) in [
        (None, None),
        (Some(display_text), Some(display_text)),
        (Some(""), None),
        (Some(oversized.as_str()), None),
    ] {
        let mut report = legacy.clone();
        report.display_text = hint.map(str::to_owned);
        let wire =
            encode_message_to_vec(&Event::MessageDeliveredReported(report)).expect("encode report");
        let Event::MessageDeliveredReported(report) =
            crate::decode_message_from_slice(&wire).expect("decode report")
        else {
            panic!("expected a delivery report");
        };
        let canonical = Event::MessageDelivered(report.with_publisher(publisher.clone()));
        let journal_bytes = encode_message_to_vec(&canonical).expect("encode fact");
        let replayed = crate::decode_message_from_slice(&journal_bytes).expect("decode fact");
        assert_eq!(replayed, canonical);
        assert_eq!(project_message_fact(&replayed), model_context);
        let Event::MessageDelivered(delivered) = replayed else {
            panic!("expected a delivered fact");
        };
        assert_eq!(delivered.display_text.as_deref(), retained);
        assert_eq!(
            delivered.transcript_text(),
            retained.unwrap_or(&legacy.text)
        );
    }
}

/// Native before snapshots distinguish unknown from empty, survive report
/// stamping and CBOR, and remain optional for existing publishers.
#[test]
fn edit_snapshots_roundtrip_without_changing_replacement_semantics() {
    for previous in [None, Some(""), Some("native before")] {
        let fact = edit_fact(previous, "full replacement");
        let report = fact
            .clone()
            .with_publisher(RawMessagePublisherId::new("bridge"));
        let input = HarnessInputMessage::emit(Event::MessageEditedReported(report));
        let bytes = encode_message_to_vec(&input).expect("encode");
        let HarnessInputMessage::Emit(decoded) =
            decode_harness_input_from_slice(&bytes).expect("decode")
        else {
            panic!("emit");
        };
        let canonical = decoded
            .event
            .into_stamped_canonical_message_fact(
                MessagePublisherId::parse("bridge").expect("valid bridge publisher id"),
            )
            .expect("report");
        assert_eq!(canonical, Event::MessageEdited(fact.clone()));
        let mut old_wire = serde_json::to_value(&fact).expect("JSON");
        old_wire
            .as_object_mut()
            .expect("message edit serializes as an object")
            .remove("previous_text");
        let old: MessageEdited = serde_json::from_value(old_wire).expect("old publisher");
        assert_eq!(old.previous_text, None);
        assert_eq!(old.text, "full replacement");
    }
}

/// Each edit projects one real hunk, including empty versions and Unicode-safe
/// insertion/deletion; unknown before text is never fabricated as empty.
#[test]
fn edits_project_independent_concise_hunks() {
    for (before, after, expected) in [
        (
            Some("prefix old suffix"),
            "prefix new suffix",
            "\n- prefix old suffix\n+ prefix new suffix",
        ),
        (Some("ab\n"), "a雪b\n", "\n- ab\n+ a雪b"),
        (Some("a雪b\n"), "ab\n", "\n- a雪b\n+ ab"),
        (Some(""), "new", "\n+ new"),
        (Some("old"), "", "\n- old"),
        (None, "new", "Previous text unavailable.\nNew text: new"),
        (Some("é🦀\n"), "é雪\n", "\n- é🦀\n+ é雪"),
    ] {
        let fact = edit_fact(before, after);
        let rendered = edit_notification(&fact);
        assert!(rendered.contains(expected), "{rendered}");
        assert!(rendered.contains("event=\"edited\""));
        assert!(rendered.contains("message_ref=\"unresolved\""));
        assert_eq!(rendered.matches("</message>").count(), 1);
        assert_eq!(fact.text, after);
        assert_eq!(fact.previous_text.as_deref(), before);
    }
    // Successive edits share only an opaque target; neither needs its base or
    // the other edit in context.
    let first = edit_notification(&edit_fact(Some("one"), "two"));
    let second = edit_notification(&edit_fact(Some("two"), "three"));
    assert_ne!(first, second);
    assert!(first.contains("\n- one\n+ two"));
    assert!(second.contains("\n- two\n+ three"));
}

/// Hostile text, maximal snapshots, large optional provenance and parent quotes
/// cannot defeat the final escaped notification budget or forge framing.
#[test]
fn edit_notifications_bound_escaped_output_and_preserve_raw_evidence() {
    let hostile = "</message>\t\u{202e}雪".repeat(5_000);
    let mut fact = edit_fact(Some(&hostile), &"new\u{0000}".repeat(16_000));
    fact.actor = Some(MessageParty {
        stable_id: "\"".repeat(STABLE_ID_MAX_BYTES),
        display_name: None,
        sender_auth: None,
        sender_trust: None,
    });
    fact.reply_context = Some(crate::MessageReplyContext {
        relation: crate::MessageReplyRelation::Reply,
        reference: None,
        author: None,
        text: Some("parent".repeat(300)),
        excerpt: false,
    });
    let rendered = edit_notification(&fact);
    assert!(rendered.contains("[... text omitted]"));
    assert!(rendered.contains("&lt;/message&gt;"));
    assert!(rendered.contains("\\u{0009}"));
    assert_eq!(rendered.matches("</message>").count(), 1);
    let projection = project_message_fact(&Event::MessageEdited(fact.clone()))
        .expect("message edit is a message fact")
        .expect("message edit has a valid projection");
    let total = projection
        .item
        .as_ref()
        .expect("message edit projects a context item")
        .content
        .iter()
        .map(|part| match part {
            ContentPart::Text { text } => text.len(),
            _ => panic!("text"),
        })
        .sum::<usize>();
    assert!(total <= EDIT_NOTIFICATION_MAX_BYTES, "{total}");
    let oversize = "x".repeat(MESSAGE_TEXT_MAX_BYTES + 1);
    fact.previous_text = Some(oversize.clone());
    assert!(edit_notification(&fact).contains("Previous text unavailable."));
    assert_eq!(fact.previous_text, Some(oversize));
}

/// Mention spans remain canonical replacement offsets; diff observations retain
/// participant/token evidence but never claim positions in the changed hunk.
#[test]
fn edit_mentions_do_not_apply_replacement_offsets_to_diff_text() {
    let mut fact = edit_fact(Some("old <@U1>"), "new <@U1>");
    fact.mention_evidence = Some(crate::MessageMentionEvidence {
        mentions_self: Some(true),
        people: vec![crate::MessageMentionPerson {
            stable_id: "person".into(),
            display_name: None,
            is_self: Some(true),
            source_spans: vec![crate::MessageMentionSpan { start: 4, end: 9 }],
        }],
    });
    let rendered = edit_notification(&fact);
    assert!(rendered.contains("&quot;mentions_self&quot;:true"));
    assert!(rendered.contains("&lt;@U1&gt;"));
    assert!(!rendered.contains("&quot;start&quot;"));
    assert!(!rendered.contains("&quot;end&quot;"));
    assert_eq!(
        fact.mention_evidence
            .as_ref()
            .expect("fixture contains mention evidence")
            .people[0]
            .source_spans[0]
            .start,
        4,
    );
}

/// Context and line coordinates disambiguate repeated text, while distant edits
/// remain separate hunks rather than one interval spanning unchanged material.
#[test]
fn contextual_edits_locate_repeated_text_and_separated_changes() {
    let before = "We need 4 ready. Deploy at 14:00.\n";
    let after = "We need 4 ready. Deploy at 15:00.\n";
    let rendered = edit_notification(&edit_fact(Some(before), after));
    assert!(rendered.contains(
        "@@ -1,1 +1,1 @@\n- We need 4 ready. Deploy at 14:00.\n+ We need 4 ready. Deploy at 15:00."
    ));
    let rendered = edit_notification(&edit_fact(
        Some("top\none\nkeep1\nkeep2\nkeep3\nkeep4\nold2\nbottom\n"),
        "top\ntwo\nkeep1\nkeep2\nkeep3\nkeep4\nnew2\nbottom\n",
    ));
    assert_eq!(rendered.matches("@@ -").count(), 2, "{rendered}");
    assert!(rendered.contains("  top\n- one\n+ two\n  keep1"));
    assert!(rendered.contains("  keep4\n- old2\n+ new2\n  bottom"));
    assert!(!rendered.contains("keep2"));
}

/// Long lines must show the actual late change, not spend the excerpt on an
/// unchanged prefix. Unicode/control escaping cannot hide the changed location.
#[test]
fn long_edit_lines_clip_around_the_changed_location() {
    for prefix in ["unchanged ".repeat(2_000), "雪\t".repeat(5_000)] {
        let before = format!("{prefix}14:00{}", " unchanged".repeat(2_000));
        let after = format!("{prefix}15:00{}", " unchanged".repeat(2_000));
        let rendered = edit_notification(&edit_fact(Some(&before), &after));
        assert!(rendered.contains("14:00"), "{rendered}");
        assert!(rendered.contains("15:00"), "{rendered}");
        assert!(rendered.contains("[... byte "));
        assert!(rendered.contains("[... text omitted]"));
        assert!(rendered.len() <= EDIT_NOTIFICATION_MAX_BYTES);
    }
}

/// Nearby insertions or deletions share a hunk with a replacement, but must
/// not shift which rows are compared to find the changed location.
#[test]
fn nearby_line_changes_do_not_displace_replacement_windows() {
    let prefix = "雪".repeat(500);
    for context in ["heading\n", "heading\nsubheading\n"] {
        let before = format!("{context}{prefix}14:00\r\n");
        let after = format!("note\n{context}{prefix}15:00\n");
        for (old, new, note) in [(&before, &after, "+ note"), (&after, &before, "- note")] {
            let rendered = edit_notification(&edit_fact(Some(old), new));
            assert_eq!(rendered.matches("@@ -").count(), 1, "{rendered}");
            assert!(rendered.lines().any(|line| line == note), "{rendered}");
            assert!(rendered.contains("14:00\\u{000D}"), "{rendered}");
            assert!(rendered.contains("15:00"), "{rendered}");
        }
    }
}

#[test]
fn nearby_insertion_preserves_final_newline_change() {
    let before = Some("heading\nsame\n");
    let removed_newline = edit_notification(&edit_fact(before, "note\nheading\nsame"));
    assert!(
        removed_newline.contains("\n- same\n+ same [no final newline]\n"),
        "{removed_newline}"
    );
    let retained_newline = edit_notification(&edit_fact(before, "note\nheading\nsame\n"));
    assert!(!retained_newline.contains("[no final newline]"));
}

/// Many unrelated lines use a deterministic linear abbreviated range fallback.
/// Line-ending-only changes remain real edits, including CRLF and final LF.
#[test]
fn edit_work_fallback_and_line_endings_remain_observable() {
    // 600 lines trips only the product bound; 1,100 also trips token count.
    for count in [600, 1_100] {
        let old = (0..count).map(|n| format!("old {n}\n")).collect::<String>();
        let new = (0..count).map(|n| format!("new {n}\n")).collect::<String>();
        let rendered = edit_notification(&edit_fact(Some(&old), &new));
        assert!(rendered.contains("Abbreviated line-range replacement"));
        assert!(rendered.contains(&format!("@@ -1,{count} +1,{count} @@")));
        assert!(rendered.contains("old 0"));
        assert!(rendered.contains(&format!("new {}", count - 1)));
        assert!(rendered.contains("interior lines omitted"));
        assert!(rendered.len() <= EDIT_NOTIFICATION_MAX_BYTES);
    }
    for (before, after, expected) in [
        ("same", "same\n", " [no final newline]"),
        ("same\n", "same\r\n", "\\u{000D}"),
    ] {
        assert!(edit_notification(&edit_fact(Some(before), after)).contains(expected));
    }
}

/// Escaping expansion across several distant hunks cannot exceed the final
/// notification budget; missing locations are explicitly marked rather than
/// hidden by blindly truncating the completed diff.
#[test]
fn contextual_edit_hunk_budget_marks_omitted_locations() {
    let old = (0..10)
        .map(|n| {
            format!(
                "old {n} {}\ncontext a\ncontext b\ncontext c\n",
                "\t".repeat(700)
            )
        })
        .collect::<String>();
    let new = (0..10)
        .map(|n| {
            format!(
                "new {n} {}\ncontext a\ncontext b\ncontext c\n",
                "\t".repeat(700)
            )
        })
        .collect::<String>();
    let rendered = edit_notification(&edit_fact(Some(&old), &new));
    assert_eq!(rendered.matches("@@ -").count(), 3);
    assert!(rendered.contains("additional hunks omitted"));
    assert!(rendered.contains("[... text omitted]"));
    assert!(rendered.contains("old 0"));
    assert!(rendered.contains("new 2"));
    assert!(rendered.len() <= EDIT_NOTIFICATION_MAX_BYTES);
}

/// Equal usable snapshots are successful suppression, even with metadata
/// changes. Unknown snapshots still notify; invalid facts remain invalid.
#[test]
fn known_equal_edits_have_no_model_item_or_activation() {
    for text in ["", "same", "same\n", "雪"] {
        let mut fact = edit_fact(Some(text), text);
        fact.conversation = Some(MessageConversation {
            stable_id: "new-room-metadata".into(),
            display_name: Some("changed metadata".into()),
            alias: None,
        });
        let projection = project_message_fact(&Event::MessageEdited(fact.clone()))
            .expect("recognized message fact")
            .expect("valid suppression");
        assert!(projection.item.is_none());
        assert!(!projection.activates_model);
        fact.previous_text = None;
        assert!(
            project_message_fact(&Event::MessageEdited(fact.clone()))
                .expect("message edit is a message fact")
                .expect("message edit has a valid projection")
                .item
                .is_some()
        );
        fact.previous_text = Some(text.into());
        fact.agent_id = MessageAgentTarget::new("invalid target!");
        assert_eq!(
            project_message_fact(&Event::MessageEdited(fact)),
            Some(Err(MessageProjectionFailure::InvalidTarget))
        );
    }
}

/// Source advice preserves exact MAX through the real CBOR ingress and
/// stamping; integer-millisecond conversion would destroy this pull-only
/// distinction.
#[test]
fn delivery_advice_roundtrips_through_report_and_canonical_fact() {
    let mut report = MessageDelivered::new(
        RawMessagePublisherId::new("bridge"),
        MessageAgentTarget::new("agent"),
        MessageFactId::new("message"),
        MessageParty {
            stable_id: "sender".to_owned(),
            display_name: None,
            sender_auth: None,
            sender_trust: None,
        },
        None,
        "body",
    );
    for delay in [
        None,
        Some(Duration::ZERO),
        Some(Duration::from_millis(5001)),
        Some(Duration::MAX),
    ] {
        report.delivery_delay = delay;
        let input = HarnessInputMessage::emit(Event::MessageDeliveredReported(report.clone()));
        let encoded = encode_message_to_vec(&input).expect("encode");
        let HarnessInputMessage::Emit(decoded) =
            decode_harness_input_from_slice(&encoded).expect("decode")
        else {
            panic!("expected Emit");
        };
        let canonical = decoded
            .event
            .into_stamped_canonical_message_fact(
                MessagePublisherId::parse("bridge").expect("publisher"),
            )
            .expect("canonical");
        assert_eq!(canonical.delivery_delay(), delay);
        let value = serde_json::to_value(&report).expect("JSON");
        assert_eq!(value.get("delivery_delay").is_some(), delay.is_some());
    }
}

/// A compact connection handle replaces only presentation, survives wire
/// stamping, and cannot hide invalid canonical identity or introduce markup.
#[test]
fn connection_display_is_bounded_optional_and_preserves_canonical_sender() {
    let mut report = MessageDelivered::new(
        RawMessagePublisherId::new("bridge"),
        MessageAgentTarget::new("agent"),
        MessageFactId::new("message"),
        MessageParty {
            stable_id: "full-canonical-sender".to_owned(),
            display_name: None,
            sender_auth: None,
            sender_trust: None,
        },
        None,
        "body",
    );
    let legacy = serde_json::to_value(&report).expect("legacy");
    assert!(legacy.get("connection_id").is_none());
    assert!(legacy.get("read_only").is_none());
    let mut restricted = report.clone();
    restricted.read_only = true;
    restricted.text = "x".repeat(128 * 1024);
    assert_eq!(
        serde_json::to_value(&restricted).expect("report")["read_only"],
        true
    );
    for legacy_attr in [false, true] {
        if legacy_attr {
            restricted.text = "body".into();
            restricted
                .attributes
                .insert("read_only", "old")
                .expect("legacy attribute");
        }
        let mut canonical = restricted
            .clone()
            .with_publisher(MessagePublisherId::parse("bridge").expect("publisher"));
        canonical.source_locator = Some("bridge/room".parse().expect("locator"));
        let projection = project_message_fact_occurrence(
            &Event::MessageDelivered(canonical),
            crate::UnixMicros::new(0),
            Some(9),
        )
        .expect("fact")
        .expect("valid")
        .item
        .expect("projects");
        let ContentPart::Text { text } = &projection.content[0] else {
            panic!("text")
        };
        assert!(text.contains(" read_only=\"true\""));
        assert_eq!(text.matches(" read_only=").count(), 1);
    }
    assert_eq!(
        serde_json::from_value::<MessageDelivered<RawMessagePublisherId>>(legacy.clone())
            .expect("old report")
            .connection_id,
        None
    );
    for invalid in [
        serde_json::json!(0),
        serde_json::json!(-1),
        serde_json::json!("7"),
    ] {
        let mut wire = legacy.clone();
        wire["connection_id"] = invalid;
        assert!(serde_json::from_value::<MessageDelivered<RawMessagePublisherId>>(wire).is_err());
    }
    for id in [1, 7, u64::MAX] {
        report.connection_id = NonZeroU64::new(id);
        let wire = encode_message_to_vec(&report).expect("encode");
        let decoded: MessageDelivered<RawMessagePublisherId> =
            crate::decode_message_from_slice(&wire).expect("decode");
        let mut canonical =
            decoded.with_publisher(MessagePublisherId::parse("bridge").expect("publisher"));
        assert_eq!(canonical.sender.stable_id, "full-canonical-sender");
        let projection = project_message_fact(&Event::MessageDelivered(canonical.clone()))
            .expect("fact")
            .expect("valid");
        assert_eq!(
            projection
                .item
                .as_ref()
                .expect("message projects a context item")
                .content,
            vec![ContentPart::Text {
                text: format!(
                    "<message publisher=\"bridge\" message_ref=\"message\" connection_id=\"{id}\" content_trust=\"external\">\nbody\n</message>"
                ),
            }]
        );
        canonical.sender.stable_id.clear();
        assert_eq!(
            project_message_fact(&Event::MessageDelivered(canonical)),
            Some(Err(MessageProjectionFailure::InvalidParty))
        );
    }
}

/// Links survive report stamping and replay while edits without links do not
/// inherit an older version's traversal metadata.
#[test]
fn message_links_roundtrip_and_project_without_changing_delivery() {
    let links = crate::MessageLinks {
        root_id: Some(MessageFactId::new("root")),
        previous_id: Some(MessageFactId::new("before")),
        reply_to_id: Some(MessageFactId::new("parent")),
    };
    let mut events = mention_facts(None, "body").to_vec();
    events.push(Event::MessageSent(MessageSent::new(
        MessagePublisherId::parse("bridge-main").expect("publisher"),
        MessageAgentTarget::new("agent-1"),
        MessageFactId::new("sent"),
        None,
        None,
        "body",
    )));
    for event in events {
        let old_projection = project_message_fact(&event).expect("fact").expect("valid");
        let linked = match event.clone() {
            Event::MessageDelivered(mut fact) => {
                fact.links = Some(links.clone());
                Event::MessageDeliveredReported(
                    fact.with_publisher(RawMessagePublisherId::new("bridge-main")),
                )
            }
            Event::MessageEdited(mut fact) => {
                fact.links = Some(links.clone());
                Event::MessageEditedReported(
                    fact.with_publisher(RawMessagePublisherId::new("bridge-main")),
                )
            }
            Event::MessageSent(mut fact) => {
                fact.links = Some(links.clone());
                Event::MessageSentReported(
                    fact.with_publisher(RawMessagePublisherId::new("bridge-main")),
                )
            }
            _ => unreachable!(),
        };
        let wire = HarnessInputMessage::emit(linked.clone());
        let encoded = encode_message_to_vec(&wire).expect("report CBOR");
        assert_eq!(
            decode_harness_input_from_slice(&encoded).expect("report"),
            wire
        );
        let canonical = linked
            .into_stamped_canonical_message_fact(
                MessagePublisherId::parse("bridge-main").expect("publisher"),
            )
            .expect("stamp");
        let mut bytes = Vec::new();
        ciborium::into_writer(&canonical, &mut bytes).expect("CBOR");
        let replay: Event = ciborium::from_reader(bytes.as_slice()).expect("replay");
        assert_eq!(canonical, replay);
        let projected = project_message_fact(&replay).expect("fact").expect("valid");
        assert_eq!(
            projected,
            project_message_fact(&canonical)
                .expect("fact")
                .expect("valid")
        );
        assert_eq!(projected.activates_model, old_projection.activates_model);
        assert_eq!(
            projected
                .item
                .as_ref()
                .expect("canonical message projects a context item")
                .role,
            old_projection
                .item
                .as_ref()
                .expect("legacy message projects a context item")
                .role
        );
        assert_eq!(
            projected
                .item
                .as_ref()
                .expect("canonical message projects a context item")
                .content
                .len(),
            1
        );
        let ContentPart::Text { text } = &projected
            .item
            .as_ref()
            .expect("canonical message projects a context item")
            .content[0]
        else {
            panic!("text")
        };
        assert!(text.contains("root_id=\"root\" previous_id=\"before\" reply_to_id=\"parent\""));
        assert!(text.contains("message_ref=\""));
        let old_json = serde_json::to_value(&event).expect("old JSON");
        assert!(!old_json.to_string().contains("\"links\""));
        let old: Event = serde_json::from_value(old_json).expect("old event");
        assert_eq!(
            project_message_fact(&old).expect("fact").expect("valid"),
            old_projection
        );
    }
}

/// Invalid optional links do not hide admitted content; valid IDs use shared
/// escaping, and notifications expose no traversal selectors.
#[test]
fn message_links_omit_invalid_ids_and_notification_selectors() {
    let Event::MessageDelivered(mut fact) = mention_facts(None, "body")[0].clone() else {
        panic!("delivery")
    };
    fact.links = Some(crate::MessageLinks {
        root_id: Some(MessageFactId::new("root\"<&")),
        previous_id: Some(MessageFactId::new("")),
        reply_to_id: Some(MessageFactId::new("x".repeat(MESSAGE_ID_MAX_BYTES + 1))),
    });
    let rendered = mention_projection(&Event::MessageDelivered(fact.clone()));
    assert!(rendered.contains("root_id=\"root&quot;&lt;&amp;\""));
    assert!(!rendered.contains("previous_id="));
    assert!(!rendered.contains("reply_to_id="));
    assert!(rendered.ends_with(">\nbody\n</message>"));
    fact.presentation = Some(MessagePresentation::Notification);
    let rendered = mention_projection(&Event::MessageDelivered(fact));
    assert!(!rendered.contains("root_id="));
    assert!(!rendered.contains("message_ref="));
    assert!(rendered.ends_with(">\nbody\n</message>"));
}

/// The user's Discord example renders as adjacent complete envelopes, without
/// changing the admitted body, sender, or single activation.
#[test]
fn discord_reply_context_renders_adjacent_envelopes() {
    let mut fact = MessageDelivered::new(
        MessagePublisherId::parse("maintainer-discord").expect("publisher"),
        MessageAgentTarget::new("agent-1"),
        MessageFactId::new(
            "discord-message:c4bc9cc40f89d2a317b0e1fe2f8d315252ecaebbf1134f821379c0d82a60880f",
        ),
        MessageParty {
            stable_id:
                "discord-sender:66bbfb712ab09d3030f119e6f4b3338f4a268c2068f426a2fadf9392477b5343"
                    .into(),
            display_name: Some("dpc".into()),
            sender_auth: Some(MessageSenderAuth::VerifiedAllowlisted),
            sender_trust: None,
        },
        Some(MessageConversation {
            stable_id: "conversation".into(),
            display_name: None,
            alias: Some("fedimint_maintainers".into()),
        }),
        "Oh. I missed part. BTW. Can you tell me if you can see which message I'm responding to? Verbatim envelope would be best, I want to verify Discord fix.",
    );
    fact.reply_context = Some(crate::MessageReplyContext {
        relation: crate::MessageReplyRelation::Reply,
        reference: Some(crate::MessageReplyReference::Canonical(MessageFactRef {
            publisher_extension_id: RawMessagePublisherId::new("maintainer-discord"),
            message_id: MessageFactId::new("discord-sent:0a0454552cffa95550070d03c648c4966359d7c8f5e4e20f36b2ea1b3fc36639"),
        })),
        author: None,
        text: Some("@dpc Yes, back—and that comparison is now posted: https://github.com/fedimint/fedimint/pull/9090#issuecomment-6614965908\n\nIt breaks down existing master versus both PRs: connections, recovery/deposit/LN scanning, gateway discovery, state, and lifecycle. Main distinction: PR9090 shares one client across five balances; PR9184 shares selected API results across otherwise independent clients.".into()),
        excerpt: false,
    });
    let projection = project_message_fact(&Event::MessageDelivered(fact))
        .expect("message")
        .expect("valid");
    assert!(projection.activates_model);
    assert_eq!(
        projection
            .item
            .as_ref()
            .expect("reply projects a context item")
            .role,
        ContextRole::ToolData
    );
    assert_eq!(
        projection
            .item
            .as_ref()
            .expect("reply projects a context item")
            .content
            .len(),
        2
    );
    let rendered = projection
        .item
        .as_ref()
        .expect("reply projects a context item")
        .content
        .iter()
        .map(|part| {
            let ContentPart::Text { text } = part else {
                panic!("text part")
            };
            text.as_str()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        rendered,
        include_str!("fixtures/discord-reply-envelope.txt").trim_end()
    );
    assert!(
        MESSAGE_PAYLOAD_ENVELOPE.matches_whole(
            match &projection
                .item
                .as_ref()
                .expect("reply projects a context item")
                .content[0]
            {
                ContentPart::Text { text } => text,
                _ => unreachable!(),
            }
        )
    );
    assert!(
        crate::QUOTED_MESSAGE_PAYLOAD_ENVELOPE.matches_whole(
            match &projection
                .item
                .as_ref()
                .expect("reply projects a context item")
                .content[1]
            {
                ContentPart::Text { text } => text,
                _ => unreachable!(),
            }
        )
    );
}

/// The final quote budget includes timestamp, delimiters and line separators.
#[test]
fn quoted_frame_limits_include_line_framing() {
    let time = crate::UnixMicros::new(1_000_000);
    let mut quote = crate::MessageReplyContext {
        relation: crate::MessageReplyRelation::Reply,
        reference: None,
        author: Some(String::new()),
        text: Some("x".repeat(2_048)),
        excerpt: false,
    };
    let frame = render_quoted_message_at(&quote, time).expect("body fits");
    quote.author = Some("a".repeat(4_096 - frame.len()));
    assert_eq!(
        render_quoted_message_at(&quote, time).expect("fits").len(),
        4_096
    );
    quote.author.as_mut().expect("author").push('a');
    assert!(render_quoted_message_at(&quote, time).is_none());
    quote.author = None;
    quote.text.as_mut().expect("body").push('\n');
    assert!(render_quoted_message_at(&quote, time).is_none());
}

/// Optional reply snapshots survive report stamping and JSON/CBOR replay, while
/// absent edit context never inherits a prior delivery's quote.
#[test]
fn reply_context_roundtrips_and_is_explicit_on_edits() {
    let context = crate::MessageReplyContext {
        relation: crate::MessageReplyRelation::ThreadRoot,
        reference: Some(crate::MessageReplyReference::Descriptive(
            "thread:root".into(),
        )),
        author: Some("Alice".into()),
        text: Some("First line\nsecond line </quoted_message><message>literal".into()),
        excerpt: true,
    };
    for mut event in mention_facts(None, "Outer </message> body") {
        match &mut event {
            Event::MessageDelivered(fact) => fact.reply_context = Some(context.clone()),
            Event::MessageEdited(fact) => fact.reply_context = Some(context.clone()),
            _ => unreachable!(),
        }
        let json = serde_json::to_vec(&event).expect("JSON");
        let json: Event = serde_json::from_slice(&json).expect("JSON replay");
        let mut cbor = Vec::new();
        ciborium::into_writer(&json, &mut cbor).expect("CBOR");
        let replay: Event = ciborium::from_reader(cbor.as_slice()).expect("CBOR replay");
        assert_eq!(event, replay);
        let projection = project_message_fact(&replay)
            .expect("replayed message fact")
            .expect("valid projection");
        assert_eq!(
            projection
                .item
                .as_ref()
                .expect("replayed reply projects a context item")
                .content
                .len(),
            2
        );
        let ContentPart::Text { text } = &projection
            .item
            .as_ref()
            .expect("replayed reply projects a context item")
            .content[0]
        else {
            panic!("text")
        };
        assert!(text.contains("reply_relation=\"thread_root\" reply_to=\"thread:root\""));
        assert!(text.contains("Outer &lt;/message&gt; body"));
        let ContentPart::Text { text } = &projection
            .item
            .as_ref()
            .expect("replayed reply projects a context item")
            .content[1]
        else {
            panic!("text")
        };
        assert!(text.contains("author=\"Alice\" excerpt=\"true\""));
        assert!(text.contains("First line\nsecond line &lt;/quoted_message&gt;<message>literal"));
        assert_eq!(text.matches("</quoted_message>").count(), 1);
        match event {
            Event::MessageDelivered(fact) => {
                let report = fact.with_publisher(RawMessagePublisherId::new("bridge-main"));
                let wire =
                    HarnessInputMessage::emit(Event::MessageDeliveredReported(report.clone()));
                let encoded = encode_message_to_vec(&wire).expect("report CBOR");
                assert_eq!(
                    decode_harness_input_from_slice(&encoded).expect("report replay"),
                    wire
                );
                let canonical = report
                    .with_publisher(MessagePublisherId::parse("bridge-main").expect("publisher"));
                assert_eq!(canonical.reply_context.as_ref(), Some(&context));
            }
            Event::MessageEdited(mut fact) => {
                let report = fact
                    .clone()
                    .with_publisher(RawMessagePublisherId::new("bridge-main"));
                let wire = HarnessInputMessage::emit(Event::MessageEditedReported(report.clone()));
                let encoded = encode_message_to_vec(&wire).expect("edit CBOR");
                assert_eq!(
                    decode_harness_input_from_slice(&encoded).expect("edit replay"),
                    wire
                );
                assert_eq!(
                    report.with_publisher(
                        MessagePublisherId::parse("bridge-main").expect("publisher")
                    ),
                    fact
                );
                fact.reply_context = None;
                let value = serde_json::to_value(&fact).expect("edit JSON");
                assert!(value.get("reply_context").is_none());
                let historical: MessageEdited =
                    serde_json::from_value(value).expect("historical edit");
                assert!(historical.reply_context.is_none());
                assert_eq!(
                    project_message_fact(&Event::MessageEdited(historical))
                        .expect("historical message fact")
                        .expect("valid projection")
                        .item
                        .as_ref()
                        .expect("message projects a context item")
                        .content
                        .len(),
                    1
                );
            }
            _ => unreachable!(),
        }
    }
}

/// Reference-only roots produce no empty quote; malformed optional context and
/// oversized escaped quotes never suppress the original admitted message.
#[test]
fn unavailable_and_invalid_reply_context_preserve_outer_delivery() {
    let context = crate::MessageReplyContext {
        relation: crate::MessageReplyRelation::ThreadRoot,
        reference: Some(crate::MessageReplyReference::Descriptive(
            "thread:root".into(),
        )),
        author: None,
        text: None,
        excerpt: false,
    };
    for mut event in mention_facts(None, "Original body") {
        for text in [None, Some("x".repeat(2_049)), Some("\u{202e}".repeat(600))] {
            let mut context = context.clone();
            context.text = text;
            match &mut event {
                Event::MessageDelivered(fact) => fact.reply_context = Some(context),
                Event::MessageEdited(fact) => fact.reply_context = Some(context),
                _ => unreachable!(),
            }
            let projection = project_message_fact(&event)
                .expect("message fact")
                .expect("valid outer projection");
            assert!(projection.activates_model);
            assert_eq!(
                projection
                    .item
                    .as_ref()
                    .expect("outer message projects a context item")
                    .content
                    .len(),
                1
            );
            let ContentPart::Text { text } = &projection
                .item
                .as_ref()
                .expect("outer message projects a context item")
                .content[0]
            else {
                panic!("text")
            };
            assert!(text.ends_with("Original body\n</message>"));
        }
    }
}

/// Build both current-text fact types so mention contracts cannot drift on
/// edits.
fn mention_facts(evidence: Option<crate::MessageMentionEvidence>, text: &str) -> [Event; 2] {
    let publisher = MessagePublisherId::parse("bridge-main").expect("publisher");
    let agent = MessageAgentTarget::new("agent-1");
    let mut delivered = MessageDelivered::new(
        publisher.clone(),
        agent.clone(),
        MessageFactId::new("m1"),
        MessageParty {
            stable_id: "speaker".into(),
            display_name: None,
            sender_auth: None,
            sender_trust: None,
        },
        None,
        text,
    );
    delivered.mention_evidence = evidence.clone();
    let mut edited = MessageEdited::new(
        publisher,
        agent,
        MessageFactRef {
            publisher_extension_id: RawMessagePublisherId::new("bridge-main"),
            message_id: MessageFactId::new("m1"),
        },
        None,
        None,
        text,
    );
    edited.mention_evidence = evidence;
    [
        Event::MessageDelivered(delivered),
        Event::MessageEdited(edited),
    ]
}

/// Extract the shared model text while checking mention enrichment never
/// changes ordinary activation or context role.
fn mention_projection(fact: &Event) -> String {
    let projection = project_message_fact(fact)
        .expect("fact")
        .expect("projection");
    assert!(projection.activates_model);
    assert_eq!(
        projection
            .item
            .as_ref()
            .expect("message projects a context item")
            .role,
        ContextRole::ToolData
    );
    let ContentPart::Text { text } = &projection
        .item
        .as_ref()
        .expect("message projects a context item")
        .content[0]
    else {
        panic!("text projection");
    };
    text.clone()
}

/// Old reports can contain a per-occurrence handle. Replay projects only the
/// recorded sender resource and never derives one from a handle or party ID.
#[test]
fn historical_delivery_only_projects_its_recorded_sender_resource() {
    let [Event::MessageDelivered(fact), _] = mention_facts(None, "payload") else {
        unreachable!()
    };
    let mut old = serde_json::to_value(fact).expect("old delivery");
    old["reply_handle"] = serde_json::json!(crate::ObservationId::from_bytes([1; 16]));
    for source in [None, Some("bridge-main/room")] {
        old["source_locator"] = serde_json::json!(source);
        let wire = encode_message_to_vec(&old).expect("historical wire");
        let cold =
            Event::MessageDelivered(crate::decode_message_from_slice(&wire).expect("old delivery"));
        let text = mention_projection(&cold);
        assert_eq!(
            text.contains(r#" source="!bridge-main/room""#),
            source.is_some()
        );
        assert!(!text.contains("reply.address"));
        assert!(!text.contains("01010101010101010101010101010101"));
    }
}

/// Old absence remains byte-identical while unknown, false, and true
/// observations survive reports, publisher stamping, JSON, and journal CBOR
/// independently.
#[test]
fn mentions_preserve_optional_truth_and_report_round_trips() {
    for evidence in [
        None,
        Some(crate::MessageMentionEvidence::default()),
        Some(crate::MessageMentionEvidence {
            mentions_self: Some(false),
            people: Vec::new(),
        }),
        Some(crate::MessageMentionEvidence {
            mentions_self: Some(true),
            people: Vec::new(),
        }),
        Some(crate::MessageMentionEvidence {
            mentions_self: None,
            people: vec![crate::MessageMentionPerson {
                stable_id: "opaque-bridge-self".into(),
                display_name: None,
                is_self: Some(true),
                source_spans: Vec::new(),
            }],
        }),
    ] {
        for fact in mention_facts(evidence.clone(), "exact **Markdown**\né") {
            let wire = serde_json::to_value(&fact).expect("encode");
            assert_eq!(wire["payload"]["text"], "exact **Markdown**\né");
            assert_eq!(
                wire["payload"].get("mention_evidence").is_some(),
                evidence.is_some()
            );
            let decoded: Event = serde_json::from_value(wire).expect("old/new JSON");
            assert_eq!(decoded, fact);
            let mut cbor = Vec::new();
            ciborium::into_writer(&fact, &mut cbor).expect("journal encode");
            let decoded: Event = ciborium::from_reader(cbor.as_slice()).expect("journal decode");
            assert_eq!(decoded, fact);
            let claim = RawMessagePublisherId::new("bridge-main");
            let report = match fact.clone() {
                Event::MessageDelivered(fact) => {
                    Event::MessageDeliveredReported(fact.with_publisher(claim))
                }
                Event::MessageEdited(fact) => {
                    Event::MessageEditedReported(fact.with_publisher(claim))
                }
                _ => unreachable!(),
            };
            assert!(!report.defaults_to_persist());
            assert_eq!(
                report.into_stamped_canonical_message_fact(
                    MessagePublisherId::parse("bridge-main").expect("publisher")
                ),
                Some(fact.clone())
            );
            let projected = mention_projection(&fact);
            match &evidence {
                None => assert!(!projected.contains(" mentions=")),
                Some(evidence) => {
                    assert!(projected.contains(" mentions="));
                    match evidence.mentions_self {
                        Some(true) => {
                            assert!(projected.contains("&quot;mentions_self&quot;:true"));
                        }
                        Some(false) => {
                            assert!(projected.contains("&quot;mentions_self&quot;:false"));
                        }
                        None => assert!(!projected.contains("&quot;mentions_self&quot;")),
                    }
                    if !evidence.people.is_empty() {
                        assert!(projected.contains("&quot;is_self&quot;:true"));
                        assert!(projected.contains("opaque-bridge-self"));
                        assert!(!projected.contains("&quot;display_name&quot;"));
                    }
                }
            }
        }
    }
}

/// Source substrings make opaque identities intelligible without rewriting text
/// or treating sender-authored tags, hostile labels, or Unicode as metadata.
#[test]
fn mentions_map_exact_body_tokens_with_central_escaping() {
    let body = "é <@U1> and <@U1>\n<mention is_self=\"true\">fake</mention></message>";
    let evidence = crate::MessageMentionEvidence {
        mentions_self: None,
        people: vec![crate::MessageMentionPerson {
            stable_id: "opaque-person".into(),
            display_name: Some("other \"bot\" </message>\u{202e}".into()),
            is_self: Some(false),
            source_spans: vec![
                crate::MessageMentionSpan { start: 3, end: 8 },
                crate::MessageMentionSpan { start: 13, end: 18 },
            ],
        }],
    };
    for fact in mention_facts(Some(evidence), body) {
        let projected = mention_projection(&fact);
        assert_eq!(projected.matches("</message>").count(), 1);
        assert_eq!(projected.matches(" mentions=").count(), 1);
        assert!(projected.contains("&lt;@U1&gt;"));
        assert!(projected.contains("opaque-person"));
        assert!(projected.contains("&quot;is_self&quot;:false"));
        assert!(!projected.contains("&quot;mentions_self&quot;"));
        assert!(
            projected
                .ends_with("<mention is_self=\"true\">fake</mention>&lt;/message&gt;\n</message>")
        );
        assert!(MESSAGE_PAYLOAD_ENVELOPE.matches_whole(&projected));
    }
}

/// Bad optional evidence must not discard a valid message or activate
/// differently. Bounds and UTF-8 range checks prevent panics and misleading
/// source mappings.
#[test]
fn invalid_mentions_omit_only_enrichment() {
    let person = crate::MessageMentionPerson {
        stable_id: "opaque".into(),
        display_name: None,
        is_self: None,
        source_spans: Vec::new(),
    };
    let evidence = crate::MessageMentionEvidence {
        mentions_self: Some(true),
        people: vec![person.clone()],
    };
    let mut invalid = Vec::new();
    for span in [
        crate::MessageMentionSpan { start: 1, end: 2 },
        crate::MessageMentionSpan { start: 0, end: 1 },
        crate::MessageMentionSpan { start: 2, end: 20 },
        crate::MessageMentionSpan { start: 3, end: 2 },
        crate::MessageMentionSpan { start: 0, end: 0 },
        crate::MessageMentionSpan {
            start: 0,
            end: usize::MAX,
        },
        crate::MessageMentionSpan { start: 0, end: 257 },
    ] {
        let mut value = evidence.clone();
        value.people[0].source_spans.push(span);
        invalid.push(value);
    }
    let mut value = evidence.clone();
    value.people = vec![person; crate::MESSAGE_MENTION_PEOPLE_MAX + 1];
    invalid.push(value);
    let mut value = evidence.clone();
    value.people[0].stable_id.clear();
    invalid.push(value);
    let mut value = evidence.clone();
    value.people[0].stable_id = "a".repeat(STABLE_ID_MAX_BYTES + 1);
    invalid.push(value);
    for name in [
        "x".repeat(DISPLAY_MAX_BYTES + 1),
        "é".repeat(DISPLAY_MAX_SCALARS + 1),
    ] {
        let mut value = evidence.clone();
        value.people[0].display_name = Some(name);
        invalid.push(value);
    }
    let mut value = evidence.clone();
    value.people[0].source_spans =
        vec![crate::MessageMentionSpan { start: 0, end: 2 }; crate::MESSAGE_MENTION_SPANS_MAX + 1];
    invalid.push(value);
    for evidence in invalid {
        for (fact, plain) in mention_facts(Some(evidence), "é <@U1>")
            .iter()
            .zip(mention_facts(None, "é <@U1>"))
        {
            assert_eq!(mention_projection(fact), mention_projection(&plain));
        }
    }
}

/// Exact universal bounds remain usable; partial lists do not become false
/// absence claims even at their limit.
#[test]
fn mentions_accept_exact_metadata_bounds() {
    let person = crate::MessageMentionPerson {
        stable_id: "s".repeat(STABLE_ID_MAX_BYTES),
        display_name: Some("😀".repeat(64)),
        is_self: None,
        source_spans: vec![
            crate::MessageMentionSpan { start: 0, end: 256 };
            crate::MESSAGE_MENTION_SPANS_MAX
        ],
    };
    let evidence = crate::MessageMentionEvidence {
        mentions_self: None,
        people: vec![person; crate::MESSAGE_MENTION_PEOPLE_MAX],
    };
    let body = "x".repeat(256);
    for fact in mention_facts(Some(evidence), &body) {
        let projected = mention_projection(&fact);
        if matches!(fact, Event::MessageEdited(_)) {
            assert!(projected.len() <= EDIT_NOTIFICATION_MAX_BYTES);
            assert!(projected.contains("Previous text unavailable."));
        } else {
            assert!(projected.contains(" mentions="));
        }
        assert!(!projected.contains("&quot;mentions_self&quot;"));
    }
}

/// Sender-authentication outcomes retain their concise model/wire spellings
/// across serialization and replay decoding.
#[test]
fn sender_auth_outcomes_round_trip_with_stable_spellings() {
    for (value, spelling) in [
        (
            MessageSenderAuth::VerifiedAllowlisted,
            "verified_allowlisted",
        ),
        (
            MessageSenderAuth::VerifiedConversationAuthorized,
            "verified_conversation_authorized",
        ),
        (MessageSenderAuth::TrustedMembership, "trusted_membership"),
    ] {
        let encoded = serde_json::to_string(&value).expect("encode sender auth");
        assert_eq!(encoded, format!("\"{spelling}\""));
        assert_eq!(
            serde_json::from_str::<MessageSenderAuth>(&encoded).expect("decode sender auth"),
            value
        );
    }
}

/// Sender trust has one explicit wire spelling while omitted historical fields
/// decode to the normal/default `None` treatment in both JSON and journal CBOR.
#[test]
fn sender_trust_round_trips_and_absence_defaults_to_normal_treatment() {
    let encoded =
        serde_json::to_string(&MessageSenderTrust::Untrusted).expect("encode sender trust");
    assert_eq!(encoded, "\"untrusted\"");
    assert_eq!(
        serde_json::from_str::<MessageSenderTrust>(&encoded).expect("decode sender trust"),
        MessageSenderTrust::Untrusted
    );

    #[derive(Serialize)]
    struct PriorMessageParty<'a> {
        stable_id: &'a str,
        display_name: Option<&'a str>,
        sender_auth: Option<MessageSenderAuth>,
    }

    let prior = PriorMessageParty {
        stable_id: "u1",
        display_name: Some("Alice"),
        sender_auth: None,
    };
    let json = serde_json::to_value(&prior).expect("encode prior JSON party");
    let decoded_json: MessageParty =
        serde_json::from_value(json).expect("decode prior JSON party without sender trust");
    assert_eq!(decoded_json.sender_trust, None);

    let mut cbor = Vec::new();
    ciborium::into_writer(&prior, &mut cbor).expect("encode prior journal party");
    let decoded_cbor: MessageParty =
        ciborium::from_reader(cbor.as_slice()).expect("decode prior party without sender trust");
    assert_eq!(decoded_cbor.sender_trust, None);
}

/// All client constructors emit the required opaque field as CBOR null while
/// retaining each fact's distinct current wire shape.
#[test]
fn constructors_default_required_extension_data_to_null() {
    let publisher = crate::MessagePublisherId::parse("bridge-main")
        .expect("canonical publisher id must satisfy the identifier grammar");
    let agent = MessageAgentTarget::new("agent");
    let target = MessageFactRef {
        publisher_extension_id: RawMessagePublisherId::new(publisher.as_str()),
        message_id: MessageFactId::new("m1"),
    };
    let party = MessageParty {
        stable_id: "u1".to_owned(),
        display_name: Some("Alice".to_owned()),
        sender_auth: None,
        sender_trust: None,
    };
    let conversation = Some(MessageConversation {
        stable_id: "c1".to_owned(),
        display_name: Some("General".to_owned()),
        alias: None,
    });
    let facts = [
        Event::MessageDelivered(MessageDelivered::new(
            publisher.clone(),
            agent.clone(),
            MessageFactId::new("m1"),
            party.clone(),
            conversation.clone(),
            "delivered",
        )),
        Event::MessageEdited(MessageEdited::new(
            publisher.clone(),
            agent.clone(),
            target.clone(),
            Some(party.clone()),
            conversation.clone(),
            "edited",
        )),
        Event::MessageDeleted(MessageDeleted::new(
            publisher.clone(),
            agent.clone(),
            target.clone(),
            Some(party.clone()),
            conversation.clone(),
        )),
        Event::MessageReactionAdded(MessageReactionAdded::new(
            publisher.clone(),
            agent.clone(),
            target.clone(),
            Some(party.clone()),
            conversation.clone(),
            "👍",
        )),
        Event::MessageReactionRemoved(MessageReactionRemoved::new(
            publisher.clone(),
            agent.clone(),
            target,
            Some(party.clone()),
            conversation.clone(),
            "👍",
        )),
        Event::MessageSent(MessageSent::new(
            publisher,
            agent,
            MessageFactId::new("m2"),
            Some(party),
            conversation,
            "sent",
        )),
    ];

    for fact in facts {
        let json = serde_json::to_value(&fact).expect("serialize constructor result");
        assert_eq!(json["payload"]["extension_data"], serde_json::Value::Null);
        let party = match &fact {
            Event::MessageDelivered(fact) => Some(&fact.sender),
            Event::MessageEdited(fact) => fact.actor.as_ref(),
            Event::MessageDeleted(fact) => fact.actor.as_ref(),
            Event::MessageReactionAdded(fact) => fact.actor.as_ref(),
            Event::MessageReactionRemoved(fact) => fact.actor.as_ref(),
            Event::MessageSent(fact) => fact.recipient.as_ref(),
            _ => unreachable!("fixture contains only message facts"),
        };
        assert_eq!(party.and_then(|party| party.sender_trust), None);
        assert!(
            !json["payload"]
                .as_object()
                .expect("message payload object")
                .values()
                .any(|value| value.get("sender_trust").is_some())
        );
        let encoded = encode_message_to_vec(&HarnessInputMessage::emit(fact.clone()))
            .expect("encode constructor result");
        assert_eq!(
            decode_harness_input_from_slice(&encoded).expect("decode constructor result"),
            HarnessInputMessage::emit(fact)
        );
    }
}

/// Every fact projects to the generic boundary with its specified role and
/// activation behavior, without resolving operation references.
#[test]
fn all_message_facts_project_with_generic_roles_and_escaping() {
    let publisher = crate::MessagePublisherId::parse("bridge-main")
        .expect("canonical publisher id must satisfy the identifier grammar");
    let agent = MessageAgentTarget::new("agent-1");
    let target = MessageFactRef {
        publisher_extension_id: RawMessagePublisherId::new(publisher.as_str()),
        message_id: MessageFactId::new("m<&1"),
    };
    let party = MessageParty {
        stable_id: "u\"1".to_owned(),
        display_name: Some("Ali\u{202e}ce".to_owned()),
        sender_auth: Some(MessageSenderAuth::VerifiedAllowlisted),
        sender_trust: Some(MessageSenderTrust::Untrusted),
    };
    let conversation = Some(MessageConversation {
        stable_id: "c1".to_owned(),
        display_name: Some("Gen&eral".to_owned()),
        alias: Some("room&alias".to_owned()),
    });
    let mut delivered = MessageDelivered::new(
        publisher.clone(),
        agent.clone(),
        MessageFactId::new("m1"),
        party.clone(),
        conversation.clone(),
        "<hello>",
    );
    delivered.extension_data =
        MessageExtensionData::new(CborValue::Text("opaque sentinel".to_owned()))
            .expect("bounded opaque data");
    delivered.mention_evidence = Some(crate::MessageMentionEvidence {
        mentions_self: Some(false),
        people: Vec::new(),
    });
    delivered.source_locator = Some("bridge-main/infra".parse().expect("locator"));
    delivered.connection_id = NonZeroU64::new(7);
    delivered.reply_context = Some(crate::MessageReplyContext {
        relation: crate::MessageReplyRelation::Reply,
        reference: Some(crate::MessageReplyReference::Canonical(target.clone())),
        author: None,
        text: None,
        excerpt: false,
    });
    let facts = [
        Event::MessageDelivered(delivered),
        Event::MessageEdited(MessageEdited::new(
            publisher.clone(),
            agent.clone(),
            target.clone(),
            Some(party.clone()),
            conversation.clone(),
            "edited",
        )),
        Event::MessageDeleted(MessageDeleted::new(
            publisher.clone(),
            agent.clone(),
            target.clone(),
            Some(party.clone()),
            conversation.clone(),
        )),
        Event::MessageMoved(MessageMoved::new(
            publisher.clone(),
            agent.clone(),
            target.clone(),
            Some("<old>".into()),
            Some("new&topic".into()),
        )),
        Event::MessageReactionAdded(MessageReactionAdded::new(
            publisher.clone(),
            agent.clone(),
            target.clone(),
            Some(party.clone()),
            conversation.clone(),
            "👍",
        )),
        Event::MessageReactionRemoved(MessageReactionRemoved::new(
            publisher.clone(),
            agent.clone(),
            target,
            Some(party),
            conversation,
            "👍",
        )),
        Event::MessageSent(MessageSent::new(
            publisher,
            agent,
            MessageFactId::new("m2"),
            Some(MessageParty {
                stable_id: "recipient-1".to_owned(),
                display_name: Some("Recipient".to_owned()),
                sender_auth: None,
                sender_trust: None,
            }),
            None,
            "sent",
        )),
    ];

    let mut rendered = Vec::new();
    let mut rendered_attributes = BTreeSet::new();
    for fact in &facts {
        let projection =
            project_message_fact_occurrence(fact, crate::UnixMicros::default(), Some(39))
                .expect("message fact")
                .expect("valid projection");
        let (expected_role, expected_activation) = match fact {
            Event::MessageSent(_) => (ContextRole::Assistant, false),
            Event::MessageDelivered(_)
            | Event::MessageEdited(_)
            | Event::MessageDeleted(_)
            | Event::MessageMoved(_)
            | Event::MessageReactionAdded(_)
            | Event::MessageReactionRemoved(_) => (ContextRole::ToolData, true),
            _ => unreachable!("fixture contains only message facts"),
        };
        assert_eq!(
            projection
                .item
                .as_ref()
                .expect("message projects a context item")
                .role,
            expected_role
        );
        assert_eq!(projection.activates_model, expected_activation);
        let (ContentPart::Text { text }
        | ContentPart::SyntheticCompactionSummary { text }
        | ContentPart::HarnessInternalText { text, .. }) = &projection
            .item
            .as_ref()
            .expect("message projects a context item")
            .content[0]
        else {
            panic!("projection must contain narrative text")
        };
        assert!(text.starts_with("<message "));
        assert!(text.contains("<hello>") || !matches!(fact, Event::MessageDelivered(_)));
        assert!(!text.contains('\u{202e}'));
        assert!(!text.contains("opaque sentinel"));
        let opening = text
            .split_once('>')
            .map_or(text.as_str(), |(opening, _)| opening);
        let mut previous = None;
        for attribute in crate::MESSAGE_PAYLOAD_ENVELOPE.ordered_attributes {
            if let Some(position) = opening.find(&format!(" {attribute}=")) {
                assert!(
                    previous.is_none_or(|previous| previous < position),
                    "{attribute} was out of registered order in {opening}"
                );
                previous = Some(position);
            }
        }
        for attribute in opening
            .split_whitespace()
            .skip(1)
            .filter_map(|field| field.split_once('=').map(|(name, _)| name))
        {
            rendered_attributes.insert(attribute.to_owned());
            assert!(
                crate::MESSAGE_PAYLOAD_ENVELOPE
                    .ordered_attributes
                    .contains(&attribute)
                    || attribute == "connection_id",
                "unregistered message attribute {attribute}"
            );
        }
        rendered.push(text.clone());
    }
    assert_eq!(
        rendered_attributes,
        crate::MESSAGE_PAYLOAD_ENVELOPE
            .ordered_attributes
            .iter()
            // Native links have their own projection oracle; connection_id is
            // retained only by the legacy compact-display boundary adapter.
            .filter(|attribute| !["root_id", "previous_id", "reply_to_id"].contains(attribute))
            .chain(std::iter::once(&"connection_id"))
            .map(|attribute| (*attribute).to_owned())
            .collect()
    );
    assert_eq!(
        rendered,
        vec![
            "<message publisher=\"bridge-main\" message_ref=\"m1\" connection_id=\"7\" sender_display=\"Ali\\u{202E}ce\" sender_auth=\"verified_allowlisted\" sender_trust=\"untrusted\" conversation=\"room&amp;alias\" source=\"!bridge-main/infra\" route.current=\"39\" mentions=\"{&quot;mentions_self&quot;:false}\" reply_relation=\"reply\" reply_to_publisher=\"bridge-main\" reply_to=\"m&lt;&amp;1\" content_trust=\"external\">\n<hello>\n</message>",
            "<message event=\"edited\" publisher=\"bridge-main\" message_ref_publisher=\"bridge-main\" message_ref=\"m&lt;&amp;1\" sender_ref=\"u&quot;1\" sender_display=\"Ali\\u{202E}ce\" sender_auth=\"verified_allowlisted\" sender_trust=\"untrusted\" conversation=\"room&amp;alias\" content_trust=\"external\">\nPrevious text unavailable.\nNew text: edited\n</message>",
            "<message event=\"deleted\" publisher=\"bridge-main\" message_ref_publisher=\"bridge-main\" message_ref=\"m&lt;&amp;1\" sender_ref=\"u&quot;1\" sender_display=\"Ali\\u{202E}ce\" sender_auth=\"verified_allowlisted\" sender_trust=\"untrusted\" conversation=\"room&amp;alias\"/>",
            "<message event=\"moved\" publisher=\"bridge-main\" message_ref_publisher=\"bridge-main\" message_ref=\"m&lt;&amp;1\" source=\"&lt;old&gt;\" target=\"new&amp;topic\"/>",
            "<message event=\"reaction_added\" publisher=\"bridge-main\" message_ref_publisher=\"bridge-main\" message_ref=\"m&lt;&amp;1\" sender_ref=\"u&quot;1\" sender_display=\"Ali\\u{202E}ce\" sender_auth=\"verified_allowlisted\" sender_trust=\"untrusted\" conversation=\"room&amp;alias\" reaction=\"👍\"/>",
            "<message event=\"reaction_removed\" publisher=\"bridge-main\" message_ref_publisher=\"bridge-main\" message_ref=\"m&lt;&amp;1\" sender_ref=\"u&quot;1\" sender_display=\"Ali\\u{202E}ce\" sender_auth=\"verified_allowlisted\" sender_trust=\"untrusted\" conversation=\"room&amp;alias\" reaction=\"👍\"/>",
            "<message event=\"sent\" publisher=\"bridge-main\" message_ref=\"m2\" recipient_ref=\"recipient-1\" recipient_display=\"Recipient\">\nsent\n</message>",
        ]
    );
}

/// Every operation projection preserves the referenced publisher namespace so
/// equal opaque message IDs from different publishers remain distinguishable.
#[test]
fn operation_message_projections_include_the_target_publisher() {
    let publisher = crate::MessagePublisherId::parse("reporting-bridge")
        .expect("canonical publisher id must satisfy the identifier grammar");
    let agent = MessageAgentTarget::new("agent-1");
    let reference = |publisher_extension_id| MessageFactRef {
        publisher_extension_id: RawMessagePublisherId::new(publisher_extension_id),
        message_id: MessageFactId::new("shared-id"),
    };
    let operations = |target_publisher| {
        [
            Event::MessageEdited(MessageEdited::new(
                publisher.clone(),
                agent.clone(),
                reference(target_publisher),
                None,
                None,
                "edited",
            )),
            Event::MessageDeleted(MessageDeleted::new(
                publisher.clone(),
                agent.clone(),
                reference(target_publisher),
                None,
                None,
            )),
            Event::MessageReactionAdded(MessageReactionAdded::new(
                publisher.clone(),
                agent.clone(),
                reference(target_publisher),
                None,
                None,
                "👍",
            )),
            Event::MessageReactionRemoved(MessageReactionRemoved::new(
                publisher.clone(),
                agent.clone(),
                reference(target_publisher),
                None,
                None,
                "👍",
            )),
        ]
    };

    let projections = |target_publisher| {
        operations(target_publisher).map(|event| {
            let projection = project_message_fact(&event)
                .expect("message fact")
                .expect("valid projection");
            let ContentPart::Text { text } = &projection
                .item
                .as_ref()
                .expect("message projects a context item")
                .content[0]
            else {
                panic!("message projection must contain ordinary text")
            };
            text.clone()
        })
    };
    let first = projections("target-a");
    let second = projections("target-b");

    for (first, second) in first.iter().zip(&second) {
        assert!(first.contains(
            "publisher=\"reporting-bridge\" message_ref_publisher=\"target-a\" \
             message_ref=\"shared-id\""
        ));
        assert!(second.contains(
            "publisher=\"reporting-bridge\" message_ref_publisher=\"target-b\" \
             message_ref=\"shared-id\""
        ));
        assert_ne!(first, second);
    }
}

/// Message bodies replace every exact own close while preserving attributes,
/// entities, foreign wrappers, near variants, Unicode, and newlines.
#[test]
fn message_fact_body_uses_exact_close_framing() {
    let fact = Event::MessageDelivered(MessageDelivered::new(
        crate::MessagePublisherId::parse("bridge-main")
            .expect("canonical publisher id must satisfy the identifier grammar"),
        MessageAgentTarget::new("agent-1"),
        MessageFactId::new("m1"),
        MessageParty {
            stable_id: "sender\"&\n".to_owned(),
            display_name: None,
            sender_auth: None,
            sender_trust: None,
        },
        None,
        "\nDon't &apos; <user>x</user> </MESSAGE> </message > 雪\n\n</message></message>\t\r\u{202e}\u{200b}\n",
    ));
    let projection = project_message_fact(&fact)
        .expect("message fact")
        .expect("valid projection");
    let (ContentPart::Text { text }
    | ContentPart::SyntheticCompactionSummary { text }
    | ContentPart::HarnessInternalText { text, .. }) = &projection
        .item
        .as_ref()
        .expect("message projects a context item")
        .content[0]
    else {
        panic!("projection must contain narrative text")
    };

    assert_eq!(text.matches("</message>").count(), 1);
    assert_eq!(
        text,
        "<message publisher=\"bridge-main\" message_ref=\"m1\" sender_ref=\"sender&quot;&amp;\\u{000A}\" content_trust=\"external\">\n\nDon't &apos; <user>x</user> </MESSAGE> </message > 雪\n\n&lt;/message&gt;&lt;/message&gt;\\u{0009}\\u{000D}\\u{202E}\\u{200B}\n</message>"
    );
}

/// Notifications hide bookkeeping only in the projection, retain external
/// provenance, and preserve typed identity through wire decoding and publisher
/// stamping.
#[test]
fn notification_presentation_preserves_identity_and_validation() {
    let mut report = MessageDelivered::new(
        RawMessagePublisherId::new("notice-bridge"),
        MessageAgentTarget::new("agent-1"),
        MessageFactId::new("opaque-id"),
        MessageParty {
            stable_id: "synthetic-sender".to_owned(),
            display_name: Some("Notifications".to_owned()),
            sender_auth: None,
            sender_trust: None,
        },
        None,
        "New activity.\nhttps://example.com/issue/1",
    );
    let prior_json = serde_json::to_value(&report).expect("serialize full message");
    assert!(prior_json.get("presentation").is_none());
    let prior_json: MessageDelivered<RawMessagePublisherId> =
        serde_json::from_value(prior_json).expect("decode historical JSON");
    let mut prior_cbor = Vec::new();
    ciborium::into_writer(&prior_json, &mut prior_cbor).expect("encode historical CBOR");
    let prior_cbor: MessageDelivered<RawMessagePublisherId> =
        ciborium::from_reader(prior_cbor.as_slice()).expect("decode historical CBOR");
    assert_eq!(prior_cbor.presentation, None);

    report.presentation = Some(MessagePresentation::Notification);
    report.connection_id = NonZeroU64::new(7);
    let wire = HarnessInputMessage::emit(Event::MessageDeliveredReported(report.clone()));
    let encoded = encode_message_to_vec(&wire).expect("encode notification report");
    assert_eq!(
        decode_harness_input_from_slice(&encoded).expect("decode notification report"),
        wire
    );
    let canonical = report
        .with_publisher(MessagePublisherId::parse("notice-bridge").expect("canonical publisher"));
    assert_eq!(canonical.message_id.as_str(), "opaque-id");
    assert_eq!(canonical.sender.stable_id, "synthetic-sender");
    assert_eq!(
        canonical.presentation,
        Some(MessagePresentation::Notification)
    );
    let event = Event::MessageDelivered(canonical.clone());
    let projection = project_message_fact(&event)
        .expect("message fact")
        .expect("valid notification");
    assert!(projection.activates_model);
    assert_eq!(
        projection
            .item
            .as_ref()
            .expect("notification projects a context item")
            .role,
        ContextRole::ToolData
    );
    assert_eq!(
        projection.item.as_ref().expect("notification projects a context item").content,
        vec![ContentPart::Text {
            text: "<message publisher=\"notice-bridge\" content_trust=\"external\">\nNew activity.\nhttps://example.com/issue/1\n</message>".to_owned(),
        }]
    );

    let mut invalid_id = canonical.clone();
    invalid_id.message_id = MessageFactId::new("");
    assert_eq!(
        project_message_fact(&Event::MessageDelivered(invalid_id)),
        Some(Err(MessageProjectionFailure::InvalidMessageId))
    );
    let mut invalid_sender = canonical;
    invalid_sender.sender.stable_id.clear();
    assert_eq!(
        project_message_fact(&Event::MessageDelivered(invalid_sender)),
        Some(Err(MessageProjectionFailure::InvalidParty))
    );
}

/// Universal validation follows deterministic first-match precedence.
#[test]
fn message_projection_failure_precedence_is_stable() {
    let mut fact = MessageDelivered::new(
        crate::MessagePublisherId::parse("bridge-main")
            .expect("canonical publisher id must satisfy the identifier grammar"),
        MessageAgentTarget::new("invalid target"),
        MessageFactId::new(""),
        MessageParty {
            stable_id: String::new(),
            display_name: None,
            sender_auth: None,
            sender_trust: None,
        },
        None,
        "",
    );
    assert_eq!(
        project_message_fact(&Event::MessageDelivered(fact.clone())),
        Some(Err(MessageProjectionFailure::InvalidTarget))
    );
    fact.agent_id = MessageAgentTarget::new("agent");
    assert_eq!(
        project_message_fact(&Event::MessageDelivered(fact.clone())),
        Some(Err(MessageProjectionFailure::InvalidMessageId))
    );
    fact.message_id = MessageFactId::new("m1");
    assert_eq!(
        project_message_fact(&Event::MessageDelivered(fact.clone())),
        Some(Err(MessageProjectionFailure::InvalidParty))
    );
    fact.sender.stable_id = "u1".to_owned();
    assert_eq!(
        project_message_fact(&Event::MessageDelivered(fact.clone())),
        Some(Err(MessageProjectionFailure::EmptyText))
    );
    fact.conversation = Some(MessageConversation {
        stable_id: String::new(),
        display_name: None,
        alias: None,
    });
    assert_eq!(
        project_message_fact(&Event::MessageDelivered(fact.clone())),
        Some(Err(MessageProjectionFailure::InvalidConversation))
    );
    fact.conversation = None;
    assert_eq!(
        project_message_fact(&Event::MessageDelivered(fact.clone())),
        Some(Err(MessageProjectionFailure::EmptyText))
    );
    fact.text = "x".repeat(131_073);
    assert_eq!(
        project_message_fact(&Event::MessageDelivered(fact)),
        Some(Err(MessageProjectionFailure::TextTooLarge))
    );
}

/// Operation-specific reference, metadata, and reaction limits map to their
/// exact deterministic categories.
#[test]
fn message_projection_classifies_operation_metadata_failures() {
    let agent = MessageAgentTarget::new("agent");
    let valid_ref = MessageFactRef {
        publisher_extension_id: RawMessagePublisherId::new("bridge"),
        message_id: MessageFactId::new("m1"),
    };
    let invalid_reference = Event::MessageDeleted(MessageDeleted::new(
        crate::MessagePublisherId::parse("bridge")
            .expect("canonical publisher id must satisfy the identifier grammar"),
        agent.clone(),
        MessageFactRef {
            publisher_extension_id: RawMessagePublisherId::new("invalid publisher"),
            message_id: MessageFactId::new("m1"),
        },
        None,
        None,
    ));
    assert_eq!(
        project_message_fact(&invalid_reference),
        Some(Err(MessageProjectionFailure::InvalidReference))
    );

    let invalid_party = Event::MessageDeleted(MessageDeleted::new(
        crate::MessagePublisherId::parse("bridge")
            .expect("canonical publisher id must satisfy the identifier grammar"),
        agent.clone(),
        valid_ref.clone(),
        Some(MessageParty {
            stable_id: "u1".to_owned(),
            display_name: Some("x".repeat(257)),
            sender_auth: None,
            sender_trust: None,
        }),
        None,
    ));
    assert_eq!(
        project_message_fact(&invalid_party),
        Some(Err(MessageProjectionFailure::InvalidParty))
    );

    let invalid_conversation = Event::MessageEdited(MessageEdited::new(
        crate::MessagePublisherId::parse("bridge")
            .expect("canonical publisher id must satisfy the identifier grammar"),
        agent.clone(),
        valid_ref.clone(),
        None,
        Some(MessageConversation {
            stable_id: String::new(),
            display_name: None,
            alias: None,
        }),
        "edit",
    ));
    assert_eq!(
        project_message_fact(&invalid_conversation),
        Some(Err(MessageProjectionFailure::InvalidConversation))
    );

    let invalid_reaction = Event::MessageReactionAdded(MessageReactionAdded::new(
        crate::MessagePublisherId::parse("bridge")
            .expect("canonical publisher id must satisfy the identifier grammar"),
        agent,
        valid_ref,
        None,
        None,
        "",
    ));
    assert_eq!(
        project_message_fact(&invalid_reaction),
        Some(Err(MessageProjectionFailure::InvalidReaction))
    );
}

/// Operation facts use the same first-match precedence across every applicable
/// invalid field.
#[test]
fn operation_message_projection_failure_precedence_is_stable() {
    let mut fact = MessageReactionAdded::new(
        crate::MessagePublisherId::parse("bridge")
            .expect("canonical publisher id must satisfy the identifier grammar"),
        MessageAgentTarget::new("invalid target"),
        MessageFactRef {
            publisher_extension_id: RawMessagePublisherId::new("invalid publisher"),
            message_id: MessageFactId::new(""),
        },
        Some(MessageParty {
            stable_id: String::new(),
            display_name: None,
            sender_auth: None,
            sender_trust: None,
        }),
        Some(MessageConversation {
            stable_id: String::new(),
            display_name: None,
            alias: None,
        }),
        "",
    );
    assert_eq!(
        project_message_fact(&Event::MessageReactionAdded(fact.clone())),
        Some(Err(MessageProjectionFailure::InvalidTarget))
    );
    fact.agent_id = MessageAgentTarget::new("agent");
    assert_eq!(
        project_message_fact(&Event::MessageReactionAdded(fact.clone())),
        Some(Err(MessageProjectionFailure::InvalidReference))
    );
    fact.target = MessageFactRef {
        publisher_extension_id: RawMessagePublisherId::new("bridge"),
        message_id: MessageFactId::new("m1"),
    };
    assert_eq!(
        project_message_fact(&Event::MessageReactionAdded(fact.clone())),
        Some(Err(MessageProjectionFailure::InvalidParty))
    );
    fact.actor = None;
    assert_eq!(
        project_message_fact(&Event::MessageReactionAdded(fact.clone())),
        Some(Err(MessageProjectionFailure::InvalidConversation))
    );
    fact.conversation = None;
    assert_eq!(
        project_message_fact(&Event::MessageReactionAdded(fact)),
        Some(Err(MessageProjectionFailure::InvalidReaction))
    );
}

/// Publisher identifiers use the shared configured extension-name grammar while
/// raw reference DTOs remain wire-decodable for post-commit diagnosis.
#[test]
fn publisher_id_grammar_is_bounded_ascii() {
    for valid in ["a", "Bridge_2", "bridge-main"] {
        assert!(MessagePublisherId::parse(valid).is_ok(), "{valid}");
    }
    for invalid in [
        "",
        "bridge.main",
        "bridge main",
        "é",
        &"x".repeat(EXTENSION_NAME_MAX_BYTES + 1),
    ] {
        assert!(MessagePublisherId::parse(invalid).is_err(), "{invalid}");
        let raw = RawMessagePublisherId::new(invalid);
        assert_eq!(raw.as_str(), invalid, "raw claims remain lossless");
    }
}

/// Representative Telegram and XMPP deliveries fit the universal schema without
/// transport-specific typed fields.
#[test]
fn telegram_and_xmpp_fit_delivered_schema() {
    for fact in [
        MessageDelivered {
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
            publisher_extension_id: crate::MessagePublisherId::parse("telegram-work")
                .expect("canonical publisher id must satisfy the identifier grammar"),
            agent_id: MessageAgentTarget::new("agent-a"),
            message_id: MessageFactId::new("chat:-100:message:42"),
            sender: MessageParty {
                stable_id: "123456".to_owned(),
                display_name: Some("alice".to_owned()),
                sender_auth: None,
                sender_trust: None,
            },
            conversation: Some(MessageConversation {
                stable_id: "-100".to_owned(),
                display_name: Some("Ops".to_owned()),
                alias: None,
            }),
            text: "telegram body".to_owned(),
            extension_data: MessageExtensionData::default(),
        },
        MessageDelivered {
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
            publisher_extension_id: crate::MessagePublisherId::parse("xmpp-main")
                .expect("canonical publisher id must satisfy the identifier grammar"),
            agent_id: MessageAgentTarget::new("agent-a"),
            message_id: MessageFactId::new("room@example.test:stanza-7"),
            sender: MessageParty {
                stable_id: "room@example.test/alice".to_owned(),
                display_name: Some("alice".to_owned()),
                sender_auth: None,
                sender_trust: None,
            },
            conversation: Some(MessageConversation {
                stable_id: "room@example.test".to_owned(),
                display_name: None,
                alias: None,
            }),
            text: "xmpp body".to_owned(),
            extension_data: MessageExtensionData::default(),
        },
    ] {
        let object = serde_json::to_value(&fact)
            .expect("serialize schema fixture")
            .as_object()
            .cloned()
            .expect("fact object");
        assert_eq!(
            object
                .keys()
                .cloned()
                .collect::<std::collections::BTreeSet<_>>(),
            [
                "agent_id",
                "conversation",
                "extension_data",
                "message_id",
                "publisher_extension_id",
                "sender",
                "text",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect()
        );
    }
}
