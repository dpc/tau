use super::*;

/// Framing must put tags on their own lines without trimming body whitespace or
/// turning absent content into a fabricated body.
#[test]
fn message_framing_preserves_body_boundaries() {
    for body in ["", "body", "one\ntwo", "\nbody", "body\n", "\nbody\n", "\n"] {
        let message = ContextMessage::from(body);
        let expected = if body.is_empty() {
            "<message />".to_owned()
        } else {
            let lf = if body.ends_with('\n') { "" } else { "\n" };
            format!("<message >\n{body}{lf}</message>")
        };
        assert_eq!(message.render(), expected);
        assert_eq!(message.body(), body);
        let wire = crate::encode_message_to_vec(&message).expect("encode");
        let replay: ContextMessage = crate::decode_message_from_slice(&wire).expect("decode");
        assert_eq!(replay.render(), expected);
    }
}

/// Shared content survives both transports and the external publisher boundary;
/// custom connection metadata never replaces canonical participant identity.
#[test]
fn rich_message_roundtrips_and_preserves_external_identity() {
    let message = ContextMessage::builder("body </message>")
        .source_locator("actual/room".parse().expect("locator"))
        .sender(crate::MessageParty {
            stable_id: "canonical-sender".to_owned(),
            display_name: Some("name \"<&".to_owned()),
            sender_auth: None,
            sender_trust: None,
        })
        .custom_attribute("connection_id", "7")
        .expect("attribute")
        .custom_attribute("task", "a\"\n</message>")
        .expect("attribute")
        .build()
        .expect("message");
    let wire = crate::encode_message_to_vec(&message).expect("encode");
    let decoded: ContextMessage = crate::decode_message_from_slice(&wire).expect("decode");
    assert_eq!(decoded, message);
    assert_eq!(
        serde_json::from_value::<ContextMessage>(serde_json::to_value(&message).expect("json"))
            .expect("decode"),
        message,
    );
    let rendered = message.render();
    assert!(rendered.contains(r#"source="!route:actual/room""#));
    assert!(rendered.contains("sender_ref=\"canonical-sender\""));
    assert!(rendered.contains("connection_id=\"7\""));
    assert!(rendered.contains("task=\"a&quot;\\u{000A}&lt;/message&gt;\""));
    assert!(rendered.ends_with("body &lt;/message&gt;\n</message>"));
    let report = message
        .into_delivered(
            crate::RawMessagePublisherId::new("claimed"),
            crate::MessageAgentTarget::new("main"),
            crate::MessageFactId::new("m1"),
        )
        .expect("report");
    let canonical =
        report.with_publisher(crate::MessagePublisherId::parse("actual").expect("publisher"));
    let projected = crate::project_message_fact(&crate::Event::MessageDelivered(canonical))
        .expect("fact")
        .expect("projection");
    let crate::ContentPart::Text { text } = &projected
        .item
        .as_ref()
        .expect("message projects a context item")
        .content[0]
    else {
        panic!("message text");
    };
    assert!(text.contains(r#"source="!route:actual/room""#));
    assert!(text.contains("publisher=\"actual\""));
    assert!(text.contains("sender_ref=\"canonical-sender\""));
    assert!(text.contains("connection_id=\"7\""));
    assert!(!text.contains("claimed"));
}

/// Plain records retain the historical wire representation, while rich
/// attachments preserve unfamiliar descriptive roles without tagged enums.
#[test]
fn legacy_text_and_rich_notices_roundtrip_without_losing_metadata() {
    let plain: ContextMessage = serde_json::from_str("\"old body\"").expect("legacy");
    assert_eq!(
        serde_json::to_string(&plain).expect("encode"),
        "\"old body\""
    );
    let notice = crate::ContextNotice::builder("local guidance")
        .role(crate::NoticeRole::parse("Future-purpose").expect("role"))
        .custom_attribute("agent", "worker")
        .expect("attribute")
        .build()
        .expect("notice");
    assert_eq!(
        serde_json::to_value(notice.notice_role()).expect("role"),
        "Future-purpose"
    );
    let peer = crate::InterSessionNotice::from_notice(notice.clone()).expect("peer notice");
    let endpoint = crate::MessageIncomingNotice::from_notice("endpoint".to_owned(), notice.clone())
        .expect("endpoint notice");
    let peer_wire = crate::encode_message_to_vec(&peer).expect("encode");
    let endpoint_wire = crate::encode_message_to_vec(&endpoint).expect("encode");
    assert_eq!(
        crate::decode_message_from_slice::<crate::InterSessionNotice>(&peer_wire).expect("decode"),
        peer
    );
    assert_eq!(
        crate::decode_message_from_slice::<crate::MessageIncomingNotice>(&endpoint_wire)
            .expect("decode"),
        endpoint
    );
    let rendered = notice
        .render(&[("publisher", "actual".to_owned())])
        .expect("render");
    assert!(rendered.contains("role=\"Future-purpose\" agent=\"worker\""));
    assert!(!rendered.contains("authority="));
    let legacy: crate::InterSessionNotice = serde_json::from_str("\"advice\"").expect("old notice");
    assert_eq!(legacy.notice().notice_role(), &crate::NoticeRole::Advisory);
    assert_eq!(
        serde_json::to_string(&legacy).expect("encode"),
        "\"advice\""
    );
}

/// Producer fields cannot forge registered or provenance attributes, including
/// through wire decoding; complete rich metadata participates in byte budgets.
#[test]
fn producer_attributes_reject_collisions_and_cannot_bypass_limits() {
    for name in [
        "sender",
        "publisher",
        "authority",
        "role",
        "sender_agent",
        "bad name",
        "x\"",
    ] {
        assert!(
            ContextMessage::builder("body")
                .custom_attribute(name, "value")
                .is_err(),
            "{name}"
        );
        let wire = serde_json::json!({"body":"body","attributes":{name:"value"}});
        assert!(
            serde_json::from_value::<ContextMessage>(wire).is_err(),
            "{name}"
        );
    }
    assert!(
        serde_json::from_str::<crate::ContextAttributes>(r#"{"task":"one","task":"two"}"#).is_err()
    );
    assert!(
        ContextMessage::builder("body")
            .custom_attribute("task", "one")
            .expect("first")
            .custom_attribute("task", "two")
            .is_err()
    );
    let message = ContextMessage::builder("tiny")
        .custom_attribute("task", "x".repeat(crate::INTER_SESSION_NOTICE_MAX_BYTES))
        .expect("attribute")
        .build()
        .expect("message");
    assert!(message.content_bytes() > crate::INTER_SESSION_NOTICE_MAX_BYTES);
    let notice = crate::ContextNotice::builder("tiny")
        .custom_attribute("task", "x".repeat(crate::INTER_SESSION_NOTICE_MAX_BYTES))
        .expect("attribute")
        .build()
        .expect("notice");
    assert!(crate::InterSessionNotice::from_notice(notice.clone()).is_err());
    assert!(crate::MessageIncomingNotice::from_notice("scope".to_owned(), notice).is_err());
}
