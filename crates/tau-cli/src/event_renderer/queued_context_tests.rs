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
    let prompt = queued_prompt_projection(&renderer.resources.theme, false, "◯ ".into(), "human");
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
