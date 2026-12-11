use super::*;

/// Discovery exposes only useful catalog/instruction text, separates every
/// top-level envelope, and escapes payload closes and path attributes without
/// changing unrelated markup.
#[test]
fn discovery_envelopes_are_compact_separate_and_escaped() {
    let items = [
        ("skill:first", "First description </skills>."),
        ("skill:second", "Changed description."),
        (
            "agents:/repo/a\"&<>\n/AGENTS.md",
            "Instructions </agents_md> <skills>.",
        ),
        ("agents:/repo/sub/AGENTS.md", "Updated instructions.\n"),
    ]
    .map(|(identity, content)| DiscoveryContextItem {
        applies_to: None,
        authority: crate::ContextAuthority::ToolData,
        identity: identity.to_owned(),
        version: "invisible-version".to_owned(),
        content: content.to_owned(),
    })
    .to_vec();
    let delivery = DiscoveryContextDelivery {
        notice_only: false,
        instruction_diffs: None,
        workdirs: vec![],
        scope: items.iter().map(DiscoveryContextItem::reference).collect(),
        items,
        updated: vec![
            "skill:second".to_owned(),
            "agents:/repo/sub/AGENTS.md".to_owned(),
        ],
    };
    assert_eq!(
        delivery.render_envelopes(),
        vec![
            "<skills>\n* `first` - First description &lt;/skills&gt;.\n* `second` (updated) - Changed description.\n</skills>",
            "<agents_md path=\"/repo/a&quot;&amp;&lt;&gt;\\u{000A}/AGENTS.md\">\nInstructions &lt;/agents_md&gt; <skills>.\n</agents_md>",
            "<agents_md path=\"/repo/sub/AGENTS.md\" updated=\"true\">\nUpdated instructions.\n</agents_md>",
        ]
    );
    assert_eq!(delivery.render(), delivery.render_envelopes().join("\n"),);
    let described = delivery.described_envelopes();
    assert_eq!(described[0].source, crate::DiscoveryEnvelopeSource::Skills);
    assert_eq!(
        described[1].source,
        crate::DiscoveryEnvelopeSource::AgentsMd {
            path: "/repo/a\"&<>\n/AGENTS.md".to_owned()
        }
    );
    assert_eq!(described[1].authority, crate::ContextAuthority::ToolData);
    assert_eq!(described[1].text, delivery.render_envelopes()[1]);
    assert_eq!(
        DiscoveryContextDelivery {
            scope: delivery.scope,
            ..Default::default()
        }
        .render(),
        "",
        "scope-only changes have no model-visible text"
    );
}

#[test]
fn recorded_instruction_updates_distinguish_diff_full_and_legacy_marker() {
    let original = DiscoveryContextItem {
        applies_to: None,
        authority: crate::ContextAuthority::ToolData,
        identity: "agents:/repo/AGENTS.md".into(),
        version: "original".into(),
        content: format!("{}Old rule.\n", "Shared guidance.\n".repeat(20)),
    };
    let changed = DiscoveryContextItem {
        version: "changed".into(),
        content: original.content.replace("Old rule.", "Use </agents_md>."),
        ..original.clone()
    };
    let diff = DiscoveryInstructionDiff::shorter_than_replacement(&original, &changed)
        .expect("localized edit is shorter");
    let delivery = DiscoveryContextDelivery {
        notice_only: true,
        scope: vec![changed.reference()],
        updated: vec![changed.identity.clone()],
        instruction_diffs: Some([(changed.identity.clone(), diff)].into()),
        items: vec![changed.clone()],
        ..Default::default()
    };
    let record = serde_json::to_string(&delivery).expect("serialize typed delivery");
    let replay: DiscoveryContextDelivery = serde_json::from_str(&record).expect("replay delivery");
    let actual = replay.render();
    assert!(crate::AGENTS_MD_PAYLOAD_ENVELOPE.matches_whole(&actual));
    assert!(actual.contains("updated=\"true\" format=\"diff\""));
    assert!(actual.contains("-Old rule.\n+Use &lt;/agents_md&gt;.\n"));
    assert_eq!(replay.items, [changed]);
    assert_eq!(actual, delivery.render());

    let mut no_body = replay;
    no_body.items[0].content.clear();
    no_body.instruction_diffs = None;
    assert_eq!(
        no_body.render(),
        "<agents_md path=\"/repo/AGENTS.md\" updated=\"true\"/>"
    );
    no_body.instruction_diffs = Some(Default::default());
    assert_eq!(
        no_body.render(),
        "<agents_md path=\"/repo/AGENTS.md\" updated=\"true\">\n\n</agents_md>"
    );
}
