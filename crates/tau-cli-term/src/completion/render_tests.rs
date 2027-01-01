mod differential_tests;

use super::*;

fn view(count: usize, selected: Option<usize>) -> CompletionView {
    CompletionView {
        candidates: (0..count)
            .map(|i| Candidate {
                label: format!("item-{i}"),
                description: "description".to_owned(),
                replacement: format!("item-{i}"),
                cursor: format!("item-{i}").len(),
                middle_fit_label: false,
                acceptance: None,
            })
            .collect(),
        selected,
    }
}

fn block_text(block: &StyledBlock) -> String {
    block
        .content
        .spans()
        .iter()
        .map(|span| span.text.as_str())
        .collect()
}

#[test]
fn menu_height_is_capped_to_percent_of_terminal_height() {
    let block = render_menu_block(&view(20, None), &Theme::new(), 80, 24);
    let text = block_text(&block);

    assert_eq!(text.lines().count(), 7);
    assert!(text.contains("item-0"));
    assert!(text.contains("item-6"));
    assert!(!text.contains("item-7"));
}

#[test]
fn selected_candidate_stays_visible_inside_capped_menu() {
    let block = render_menu_block(&view(20, Some(15)), &Theme::new(), 80, 24);
    let text = block_text(&block);

    assert_eq!(text.lines().count(), 7);
    assert!(text.contains("item-15"));
    assert!(!text.contains("item-0"));
}

#[test]
fn multiline_candidates_share_the_menu_row_and_width_caps() {
    let mut view = view(10, Some(3));
    for (i, candidate) in view.candidates.iter_mut().enumerate() {
        candidate.label = format!("item-{i}\r\nnext");
        candidate.description = format!("first\rsecond\n{}", "wide ".repeat(30));
        candidate.replacement = candidate.label.clone();
        candidate.cursor = candidate.replacement.len();
        candidate.middle_fit_label = i == 3;
    }

    let text = block_text(&render_menu_block(&view, &Theme::new(), 80, 24));
    let rows: Vec<_> = text.split('\n').collect();

    assert_eq!(rows.len(), 7, "{text:?}");
    for (i, row) in rows.into_iter().enumerate() {
        assert!(!row.contains('\r'), "{row:?}");
        assert!(display_width(row) <= 80, "{row:?}");
        assert!(
            row.contains(&format!("item-{i} next  first second ")),
            "{row:?}"
        );
        assert!(row.contains('…'), "{row:?}");
        let candidate = &view.candidates[i];
        assert_eq!(candidate.replacement, format!("item-{i}\r\nnext"));
        assert_eq!(candidate.cursor, candidate.replacement.len());
    }
}

#[test]
fn long_candidates_are_truncated_to_one_terminal_row() {
    let view = CompletionView {
        candidates: vec![Candidate {
            label: "./this/is/a/very/long/path/that/would/wrap/without/truncation".to_owned(),
            description: "directory".to_owned(),
            replacement: String::new(),
            cursor: 0,
            middle_fit_label: false,
            acceptance: None,
        }],
        selected: None,
    };
    let block = render_menu_block(&view, &Theme::new(), 24, 24);
    let text = block_text(&block);

    assert_eq!(text.lines().count(), 1);
    assert!(display_width(text.as_str()) <= 24);
    assert!(text.contains('…'));
}

#[test]
fn emoji_candidates_are_truncated_by_grapheme_width() {
    let view = CompletionView {
        candidates: vec![Candidate {
            label: "⚠️x".to_owned(),
            description: "👩‍💻x".to_owned(),
            replacement: String::new(),
            cursor: 0,
            middle_fit_label: false,
            acceptance: None,
        }],
        selected: None,
    };
    let block = render_menu_block(&view, &Theme::new(), 6, 24);
    let text = block_text(&block);

    assert_eq!(text.lines().count(), 1);
    assert!(display_width(text.as_str()) <= 6, "{text:?}");
    assert!(text.contains('…'));
}

#[test]
fn very_narrow_completion_menu_does_not_wrap() {
    let view = CompletionView {
        candidates: vec![Candidate {
            label: "abcdef".to_owned(),
            description: "description".to_owned(),
            replacement: String::new(),
            cursor: 0,
            middle_fit_label: false,
            acceptance: None,
        }],
        selected: None,
    };
    let block = render_menu_block(&view, &Theme::new(), 3, 24);
    let text = block_text(&block);

    assert_eq!(text.lines().count(), 1);
    assert!(display_width(text.as_str()) <= 3, "{text:?}");
}

/// The menu owns width-dependent abbreviation, not the command or insertion
/// path. Narrow rows distinguish common prefixes while keeping previews
/// aligned.
#[test]
fn identity_completions_fit_both_ends_without_changing_replacements() {
    for (command, first, second) in [
        (
            ":prompt respond",
            "very-long-agent-name-for-completion/172",
            "very-long-agent-name-for-completion/173",
        ),
        (
            ":blob export clipboard",
            "aabbccddeeff0011223344fe",
            "aabbccddeeff0011223344ff",
        ),
    ] {
        let data = CompletionData::new();
        data.set_arg_completions(
            CommandName::new(command),
            vec![
                CompletionItem::new(first, "first preview with a larger payload")
                    .with_middle_fit_label(),
                CompletionItem::new(second, "next preview").with_middle_fit_label(),
            ],
        );
        let buffer = format!("{command} ");
        let view = CompletionView {
            candidates: build_candidates(&[], &data, &buffer, buffer.len()),
            selected: Some(0),
        };
        let wide = block_text(&render_menu_block(&view, &Theme::new(), 100, 24));
        let narrow = block_text(&render_menu_block(&view, &Theme::new(), 33, 24));
        for (i, (value, description)) in
            [(first, "first"), (second, "next")].into_iter().enumerate()
        {
            let suffix = &value[value.len() - 4..];
            assert!(wide.contains(&format!("{value} ")), "{wide}");
            let row = narrow.lines().nth(i).expect("visible candidate");
            assert!(row.contains(&format!("{suffix}  {description}")), "{row}");
            assert!(row.contains('…') && display_width(row) <= 33, "{row}");
            assert_eq!(view.candidates[i].replacement, format!("{buffer}{value}"));
            assert_eq!(view.candidates[i].cursor, buffer.len() + value.len());
        }
        assert_eq!(
            narrow
                .lines()
                .next()
                .expect("first candidate")
                .find("first"),
            narrow
                .lines()
                .nth(1)
                .expect("second candidate")
                .find("next")
        );
        assert_eq!(
            block_text(&render_menu_block(&view, &Theme::new(), 100, 24)),
            wide
        );
    }
}
