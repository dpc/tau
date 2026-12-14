use super::*;
use crate::harness::compaction_supplement;

/// Build ordinary text history with explicit retained role/framing.
fn text(text: &str) -> ContextItem {
    ContextItem::Message(tau_proto::MessageItem {
        provider_content: Vec::new(),
        role: tau_proto::ContextRole::User,
        content: vec![ContentPart::Text {
            text: text.to_owned(),
        }],
        phase: None,
        responses_raw_json: None,
    })
}

/// A large unchanged suffix must not masquerade as growth caused by compaction;
/// replacing two framed messages with one removes both content and one framing.
#[test]
fn fixed_recipe_and_suffix_preserve_the_same_reduction() {
    let prefix = vec![text(&"p".repeat(400)), text(&"p".repeat(400))];
    let suffix = vec![text(&"s".repeat(4000))];
    let replacement = vec![text(&"r".repeat(40))];
    let result = measure(Estimator::Codex, Some(100), &prefix, &suffix, &replacement);
    assert_eq!(result.prefix_before, Some(TokenCount::new(208)));
    assert_eq!(result.replacement_after, Some(TokenCount::new(14)));
    assert_eq!(result.total_before, Some(TokenCount::new(1312)));
    assert_eq!(result.total_after, Some(TokenCount::new(1118)));
    let arrived = measure(
        Estimator::Codex,
        Some(100),
        &prefix,
        &[suffix, vec![text("late")]].concat(),
        &replacement,
    );
    assert_eq!(
        arrived.total_before.expect("arrived before").get()
            - result.total_before.expect("before").get(),
        5
    );
    assert_eq!(
        arrived.total_after.expect("arrived after").get()
            - result.total_after.expect("after").get(),
        5
    );
}

/// Opaque replay uses audited normalization, not ciphertext/JSON tokenization.
#[test]
fn opaque_replacement_uses_versioned_normalization() {
    let opaque = tau_proto::OpaqueProviderItem::from_raw_json(format!(
        r#"{{"type":"compaction","encrypted_content":"{}"}}"#,
        "x".repeat(1200)
    ))
    .expect("valid compaction");
    let result = measure(
        Estimator::Codex,
        Some(10),
        &[text(&"p".repeat(4000))],
        &[],
        &[ContextItem::Compaction(opaque)],
    );
    assert_eq!(result.estimator, "tau-codex-visible-v2");
    assert_eq!(result.replacement_after, Some(TokenCount::new(104)));
    assert_eq!(result.total_after, Some(TokenCount::new(114)));
    let reasoning = tau_proto::OpaqueProviderItem::from_raw_json(format!(
        r#"{{"type":"reasoning","encrypted_content":"{}"}}"#,
        "x".repeat(1200)
    ))
    .expect("valid reasoning");
    assert_eq!(
        item_tokens(Estimator::Codex, &ContextItem::Reasoning(reasoning.clone())),
        Some(67)
    );
    assert_eq!(
        item_tokens(
            Estimator::ChatCompletions,
            &ContextItem::Reasoning(reasoning)
        ),
        None
    );
    let chat_reasoning = OpaqueProviderItem::from_raw_json(
        r#"{"type":"chat_completions_reasoning","reasoning_content":"a thought"}"#,
    )
    .expect("legacy Chat reasoning");
    assert_eq!(
        item_tokens(
            Estimator::ChatCompletions,
            &ContextItem::Reasoning(chat_reasoning)
        ),
        Some(3)
    );
}

/// Local generation is measured only after the private narrative becomes the
/// installed synthetic user message, with replayable reasoning and the same
/// suffix on both sides.
#[test]
fn local_summary_counts_the_installed_user_replacement() {
    let narrative =
        ContextItem::LocalCompactionNarrative(tau_proto::LocalCompactionNarrativeItem {
            narrative: "r".repeat(40),
        });
    let replacement = compaction_supplement::compose(&[narrative])
        .expect("accepted narrative")
        .expect("local summary");
    let result = measure(
        Estimator::ChatCompletions,
        Some(10),
        &[
            text(&"p".repeat(400)),
            ContextItem::ReasoningText(tau_proto::ReasoningTextItem {
                kind: ReasoningTextKind::Full,
                text: "t".repeat(80),
            }),
            ContextItem::ReasoningText(tau_proto::ReasoningTextItem {
                kind: ReasoningTextKind::Summary,
                text: "s".repeat(400),
            }),
        ],
        &[text(&"a".repeat(40))],
        replacement.items(),
    );
    assert_eq!(result.estimator, "tau-chat-completions-visible-v2");
    assert_eq!(result.prefix_before, Some(TokenCount::new(124)));
    assert_eq!(result.total_before, Some(TokenCount::new(148)));
    assert_eq!(result.replacement_after, Some(TokenCount::new(14)));
    assert_eq!(result.total_after, Some(TokenCount::new(38)));
}

/// Unknown content and overflow affect only the dependent measurements, never
/// become zero, and do not erase a supported replacement contribution.
#[test]
fn unsupported_and_overflow_remain_unknown() {
    let unknown = ContextItem::UnknownProviderItem(
        tau_proto::OpaqueProviderItem::from_raw_json(r#"{"type":"future_media","data":"x"}"#)
            .expect("valid unknown item"),
    );
    let result = measure(
        Estimator::ChatCompletions,
        Some(10),
        std::slice::from_ref(&unknown),
        &[],
        &[text("r")],
    );
    assert_eq!(result.prefix_before, None);
    assert_eq!(result.total_before, None);
    assert_eq!(result.total_after, Some(TokenCount::new(15)));
    let result = measure(
        Estimator::Codex,
        Some(10),
        &[text("p")],
        &[unknown],
        &[text("r")],
    );
    assert_eq!(result.total_before, None);
    assert_eq!(result.total_after, None);
    assert_eq!(result.prefix_before, Some(TokenCount::new(5)));
    let result = measure(
        Estimator::Codex,
        Some(u64::MAX),
        &[text("p")],
        &[],
        &[text("r")],
    );
    assert_eq!(result.total_before, None);
    assert_eq!(result.total_after, None);
    assert_eq!(
        measure(Estimator::Codex, Some(0), &[], &[], &[]).total_before,
        Some(TokenCount::new(0))
    );
}

/// Count the requested action, not provider IDs, wrapper syntax, or unexamined
/// extensions. In particular a familiar outer type is insufficient by itself.
#[test]
fn hosted_search_counts_only_understood_replay() {
    let replay = |id: &str, action: serde_json::Value| {
        ContextItem::UnknownProviderItem(OpaqueProviderItem::from_raw_json(
            serde_json::json!({"type":"web_search_call", "id":id, "status":"completed", "action":action}).to_string()
        ).expect("opaque search"))
    };
    let find =
        serde_json::json!({"type":"find_in_page", "url":"https://example.org", "pattern":"abc"});
    let small = replay("ws", find.clone());
    let tokens = item_tokens(Estimator::Codex, &small).expect("known find action");
    assert_eq!(
        item_tokens(Estimator::Codex, &replay(&"x".repeat(2048), find.clone())),
        Some(tokens)
    );
    let mut larger = find.clone();
    larger["pattern"] = format!("abc{}", "x".repeat(400)).into();
    assert_eq!(
        item_tokens(Estimator::Codex, &replay("ws", larger)),
        Some(tokens + 100)
    );
    assert_eq!(item_tokens(Estimator::ChatCompletions, &small), None);
    for action in [
        serde_json::json!({"type":"future"}),
        serde_json::json!({"type":"search", "queries":[false]}),
        serde_json::json!({"type":"search", "query":"x", "future_media":"..."}),
    ] {
        assert_eq!(item_tokens(Estimator::Codex, &replay("ws", action)), None);
    }
}
