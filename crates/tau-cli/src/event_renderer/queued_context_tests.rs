use std::num::NonZeroU64;

/// Incoming headers use the exact user-prompt queued style, independently of
/// body/code styling; compact layouts retain the suffix under width pressure.
#[test]
fn queued_context_marker_style_and_compact_priority_match_user_prompts() {
    let mut renderer = renderer_for_agent_id_tests();
    renderer.resources.theme = tau_themes::Theme::parse(
        r#"{styles: {
            "system.info": {fg: "blue"},
            "markdown.code": {fg: "green"},
            "queued.indicator": {fg: "yellow", italic: true}
        }}"#,
    )
    .expect("theme")
    .into();
    let agent = tau_proto::AgentId::parse("worker").expect("agent");
    let item = tau_proto::QueuedContextItem::ExternalMessage {
        publisher: tau_proto::MessagePublisherId::parse("bridge").expect("publisher"),
        message_id: tau_proto::MessageFactId::new("message"),
    };
    renderer.handle(&tau_proto::Event::AgentStatsUpdated(
        tau_proto::AgentStatsUpdated {
            session_id: "s1".parse().expect("session"),
            agent_id: agent.clone(),
            work_status: Default::default(),
            navigation_mode: tau_proto::AgentNavigationMode::Active,
            runtime_state: tau_proto::AgentRuntimeState::Idle,
            turn_activity: tau_proto::AgentTurnActivity::Idle,
            tools: Default::default(),
            context: Default::default(),
            inner_turns_total: None,
            queued_context_items: Some(vec![item.clone()]),
            estimated_api_cost: Default::default(),
            creator_subtree_estimated_api_cost: Default::default(),
        },
    ));
    let owner = (agent, item);
    let block = renderer.external_message_block(
        "External `bridge` message",
        "External `bridge` message:\nbody\nlast",
        Some(&owner),
    );
    let plain = block
        .content
        .spans()
        .iter()
        .map(|span| span.text.as_str())
        .collect::<String>();
    assert_eq!(plain, "■ External `bridge` message: (queued)\nbody\nlast");
    let marker = block
        .content
        .spans()
        .iter()
        .find(|span| span.text == " (queued)")
        .expect("marker");
    let prompt = queued_prompt_projection(&renderer.resources.theme, false, "○ ".into(), "human");
    assert_eq!(marker.style, prompt.labels[0].spans()[0].style);
    assert_eq!(marker.style.fg, Some(tau_cli_term::Color::Yellow));
    assert!(marker.style.italic);
    renderer.toggle_verbose_mode();
    let compact =
        renderer.external_message_block("External `bridge` message", "unused", Some(&owner));
    let row = compact
        .priority_line_content()
        .expect("compact priority row")
        .layout(20);
    let text = row.iter().map(|cell| cell.ch).collect::<String>();
    assert!(text.trim_end().ends_with(" (queued)"), "{text:?}");
    assert!(
        !renderer
            .external_message_block("outgoing", "outgoing", None)
            .content
            .spans()
            .iter()
            .any(|span| span.text.contains("(queued)"))
    );
}
use crate::event_renderer::prompt_projection::queued_prompt_projection;
use crate::event_renderer::tests::renderer_for_agent_id_tests;

#[test]
fn compact_incoming_route_uses_available_heading_width() {
    use tau_proto::{Event, MessageAgentTarget, MessageDelivered, MessageFactId, MessageParty};

    use crate::message_fact_render::{MessageFactTargetContext, render};

    let mut renderer = {
        let mut renderer = renderer_for_agent_id_tests();
        renderer.presentation.verbose_mode = false;
        renderer
    };
    let mut fact = MessageDelivered::new(
        "gccp".parse().expect("publisher"),
        MessageAgentTarget::new("worker"),
        MessageFactId::new("route-message"),
        MessageParty {
            stable_id: "opaque-sender".into(),
            display_name: None,
            sender_auth: None,
            sender_trust: None,
        },
        None,
        "body",
    );
    fact.connection_id = NonZeroU64::new(7);
    fact.source_locator = Some("gccp/william/tau-nix-builds".parse().expect("route"));
    let event = Event::MessageDelivered(fact);
    let (compact, verbose) = render(&event, MessageFactTargetContext::Implied).expect("message");
    let block = renderer.external_message_block_with_detail(
        &super::ExternalMessageHeading::Fact(compact),
        &verbose,
        None,
        None,
    );
    let line = block.priority_line_content().expect("compact priority row");
    let at_width = |width| {
        line.layout(width)
            .iter()
            .map(|cell| cell.ch)
            .collect::<String>()
    };
    assert_eq!(
        at_width(80).trim_end(),
        "■ External message received via \"!gccp/william/tau-nix-builds\""
    );
    assert_eq!(
        at_width(50).trim_end(),
        "■ External message received via \"!gccp/wi┄-builds\""
    );

    let owner = (
        tau_proto::AgentId::parse("worker").expect("agent"),
        tau_proto::QueuedContextItem::from_event(&event).expect("queue identity"),
    );
    mark_queued(&mut renderer, &owner);
    let (compact, verbose) = render(&event, MessageFactTargetContext::Explicit).expect("fact");
    let compact = super::ExternalMessageHeading::Fact(compact);
    let block = renderer.external_message_block_with_detail(&compact, &verbose, None, Some(&owner));
    let line = block.priority_line_content().expect("compact queued route");
    let row = line
        .layout(40)
        .iter()
        .map(|cell| cell.ch)
        .collect::<String>();
    assert!(
        row.starts_with("■ Message via \"!g") && row.contains("┄"),
        "{row}"
    );
    assert!(row.trim_end().ends_with("\" → worker (queued)"), "{row}");
}

/// The compact scheduler row retains the full escaped fields for wide
/// terminals, and preserves their boundaries and attribution under pressure.
#[test]
fn queued_external_fact_fits_each_metadata_field_without_cutting_escapes() {
    use tau_proto::{
        Event, MessageAgentTarget, MessageConversation, MessageDelivered, MessageFactId,
        MessageParty,
    };

    use crate::message_fact_render::{MessageFactTargetContext, render};

    let mut renderer = renderer_for_agent_id_tests();
    renderer.presentation.verbose_mode = false;
    let publisher = format!("bridge-{}-p", "publisher".repeat(6));
    let sender = format!("se\"a{}\u{202e}d-x", "sender".repeat(8));
    let conversation = format!("co\\a{}d-y", "conversation".repeat(7));
    let agent = tau_proto::AgentId::parse("worker").expect("agent");
    let event = Event::MessageDelivered(MessageDelivered::new(
        publisher.parse().expect("publisher"),
        MessageAgentTarget::new("worker"),
        MessageFactId::new("queued-long-metadata"),
        MessageParty {
            stable_id: sender.clone(),
            display_name: None,
            sender_auth: None,
            sender_trust: None,
        },
        Some(MessageConversation {
            stable_id: conversation.clone(),
            display_name: None,
            alias: None,
        }),
        "never inline",
    ));
    let item = tau_proto::QueuedContextItem::from_event(&event).expect("queue identity");
    let owner = (agent, item);
    mark_queued(&mut renderer, &owner);
    let (heading, verbose) = render(&event, MessageFactTargetContext::Explicit).expect("fact");
    let block = renderer.external_message_block_with_detail(
        &super::ExternalMessageHeading::Fact(heading),
        &verbose,
        None,
        Some(&owner),
    );
    let line = block.priority_line_content().expect("compact fact");
    let at_width = |width| {
        let row = line.layout(width);
        assert_eq!(
            row.iter().map(tau_cli_term::Cell::col_width).sum::<usize>(),
            width
        );
        row.iter()
            .map(|cell| cell.ch)
            .collect::<String>()
            .trim_end()
            .to_owned()
    };

    let wide = at_width(300);
    let escaped_sender = sender
        .replace('"', r#"\""#)
        .replace('\u{202e}', r"\u{202E}");
    let escaped_conversation = conversation.replace('\\', r"\\");
    assert_eq!(
        wide,
        format!(
            "■ External `{publisher}` message from \"{escaped_sender}\" in \"{escaped_conversation}\" for Tau target worker (queued)"
        )
    );
    let narrow = at_width(90);
    assert!(
        narrow.contains("-p` message from \"se┄-x\" in \"co┄-y\""),
        "{narrow}"
    );
    assert!(
        narrow.ends_with(" for Tau target worker (queued)"),
        "{narrow}"
    );
    // Widths cutting through escape sequences must omit the whole escape.
    for width in 90..300 {
        let row = at_width(width);
        for (prefix, _) in row.match_indices('┄') {
            let slashes = row[..prefix]
                .bytes()
                .rev()
                .take_while(|byte| *byte == b'\\')
                .count();
            assert_eq!(slashes % 2, 0, "{row}");
        }
        assert!(!row.contains("┄u{") && !row.contains("┄}"), "{row}");
    }
    assert_eq!(at_width(300), wide);
    assert!(verbose.ends_with(":\nnever inline"));
}

/// A moved notification allocates both endpoint labels and the scoped
/// reference separately, instead of clipping the complete sentence.
#[test]
fn compact_moved_fact_keeps_endpoint_and_reference_suffixes() {
    use tau_proto::{Event, MessageAgentTarget, MessageFactId, MessageFactRef, MessageMoved};

    use crate::message_fact_render::{MessageFactTargetContext, render};

    let mut renderer = renderer_for_agent_id_tests();
    renderer.presentation.verbose_mode = false;
    let source = format!("old-{}-a", "location".repeat(7));
    let destination = format!("new-{}-b", "location".repeat(7));
    let id = format!("id-{}-c", "record".repeat(7));
    let namespace = format!("origin-{}-z", "transport".repeat(10));
    let event = Event::MessageMoved(MessageMoved::new(
        "bridge".parse().expect("publisher"),
        MessageAgentTarget::new("worker"),
        MessageFactRef {
            publisher_extension_id: tau_proto::RawMessagePublisherId::new(&namespace),
            message_id: MessageFactId::new(&id),
        },
        Some(source.clone()),
        Some(destination.clone()),
    ));
    let (heading, verbose) = render(&event, MessageFactTargetContext::Implied).expect("fact");
    let block = renderer.external_message_block_with_detail(
        &super::ExternalMessageHeading::Fact(heading),
        &verbose,
        None,
        None,
    );
    let line = block.priority_line_content().expect("compact fact");
    let at_width = |width| {
        line.layout(width)
            .iter()
            .map(|cell| cell.ch)
            .collect::<String>()
    };
    let wide = at_width(340);
    assert!(
        wide.contains(&format!(
            "message moved from {source} to {destination} for message `{namespace}`/{id}"
        )),
        "{wide}"
    );
    let narrow = at_width(80);
    assert!(narrow.contains("┄"), "{narrow}");
    assert!(
        narrow.contains("-a to ne┄-b for message `or┄-z`/id┄-c"),
        "{narrow}"
    );
}

/// Publishes the scheduler snapshot for an already identified incoming fact.
fn mark_queued(
    renderer: &mut super::EventRenderer,
    owner: &(tau_proto::AgentId, tau_proto::QueuedContextItem),
) {
    renderer.handle(&tau_proto::Event::AgentStatsUpdated(
        tau_proto::AgentStatsUpdated {
            session_id: "s1".parse().expect("session"),
            agent_id: owner.0.clone(),
            work_status: Default::default(),
            navigation_mode: tau_proto::AgentNavigationMode::Active,
            runtime_state: tau_proto::AgentRuntimeState::Idle,
            turn_activity: tau_proto::AgentTurnActivity::Idle,
            tools: Default::default(),
            context: Default::default(),
            inner_turns_total: None,
            queued_context_items: Some(vec![owner.1.clone()]),
            estimated_api_cost: Default::default(),
            creator_subtree_estimated_api_cost: Default::default(),
        },
    ));
}

#[test]
fn compact_invalid_fact_keeps_attribution_on_narrow_terminal() {
    use tau_proto::{Event, MessageAgentTarget, MessageDelivered, MessageFactId, MessageParty};

    use crate::message_fact_render::{MessageFactTargetContext, render};

    let mut renderer = renderer_for_agent_id_tests();
    renderer.presentation.verbose_mode = false;
    let event = Event::MessageDelivered(MessageDelivered::new(
        "bridge".parse().expect("publisher"),
        MessageAgentTarget::new("invalid target"),
        MessageFactId::new("message"),
        MessageParty {
            stable_id: "sender".into(),
            display_name: None,
            sender_auth: None,
            sender_trust: None,
        },
        None,
        "private body",
    ));
    let (heading, verbose) =
        render(&event, MessageFactTargetContext::Explicit).expect("invalid fact");
    let block = renderer.external_message_block_with_detail(
        &super::ExternalMessageHeading::Fact(heading),
        &verbose,
        None,
        None,
    );
    let line = block.priority_line_content().expect("compact diagnostic");
    let at_width = |width| {
        line.layout(width)
            .iter()
            .map(|cell| cell.ch)
            .collect::<String>()
    };
    let wide = at_width(100);
    let narrow = at_width(40);
    assert_eq!(
        wide.trim_end(),
        "■ Unprojectable message.delivered from `bridge`: invalid_target"
    );
    assert_eq!(narrow.trim_end(), "■ `bridge` delivered: invalid_target");
    assert!(!verbose.contains("private body"));
}
