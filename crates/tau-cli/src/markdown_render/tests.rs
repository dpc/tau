use std::env::VarError;
use std::fmt::Write as _;

use proptest::prelude::*;
use proptest::test_runner::{Config as ProptestConfig, TestCaseError, TestRunner};

use super::*;

fn markdown_test_theme() -> tau_themes::Theme {
    tau_themes::Theme::parse(
        r##"{
            styles: {
                "shell.output": { },
                "user.prompt": { fg: "magenta", bg: "#101010" },
                "agent.response": { fg: "cyan", bg: "#101010" },
                "prompt.marker.submitted": { fg: "red" },
                "markdown.strong": { bold: true, underline: true },
                "markdown.emphasis": { italic: true },
                "markdown.strikethrough": { fg: "gray", strikethrough: true },
                "markdown.heading": { bold: true, underline: true },
                "markdown.list.marker": { bold: true },
                "markdown.code": { bg: "#111111" },
                "markdown.code.block": { bg: "#111111" },
                "markdown.escape": { bg: "#222222" },
                "markdown.link": { fg: "red", bold: true },
                "progress.indicator": { fg: "cyan" },
            }
        }"##,
    )
    .expect("valid markdown test theme")
}

/// A custom theme can leave thinking code at the base thinking style.
#[test]
fn thinking_code_inherits_base_when_custom_theme_omits_its_style() {
    let theme = tau_themes::Theme::parse(
        r#"{
            styles: {
                "agent.thinking": { fg: "dark_grey", bg: "black", italic: true },
                "markdown.code": { fg: "blue" },
                "markdown.code.block": { fg: "dark_cyan" },
            }
        }"#,
    )
    .expect("valid custom theme");
    let source = "plain `inline`\n    indented\n```\nliteral\n```\n";
    let block = markdown_block(&theme, names::AGENT_THINKING, source);
    assert_eq!(
        block
            .content
            .spans()
            .iter()
            .map(|span| span.text.as_str())
            .collect::<String>(),
        source
    );
    for span in block.content.spans() {
        assert_eq!(span.style.fg, Some(tau_cli_term::Color::DarkGrey));
        assert_eq!(span.style.bg, Some(tau_cli_term::Color::Black));
        assert!(span.style.italic);
    }
}

/// Fenced bodies must have independent role-aware styles in static and streamed
/// rendering while preserving delimiters, inline code, and literal body text.
#[test]
fn fenced_bodies_use_role_styles_in_static_and_streaming_rendering() {
    let theme = tau_themes::Theme::parse(
        r#"{
            styles: {
                "agent.response": { fg: "cyan" },
                "user.prompt": { fg: "white" },
                "user.prompt.queued": { fg: "white" },
                "markdown.code": { fg: "blue" },
                "markdown.code.user": { fg: "magenta" },
                "markdown.code.block": { fg: "dark_cyan" },
                "markdown.code.block.user": { fg: "grey" },
            }
        }"#,
    )
    .expect("valid role-aware code theme");
    for base in [
        names::AGENT_RESPONSE,
        names::USER_PROMPT,
        names::USER_PROMPT_QUEUED,
    ] {
        for fence in ["```", "~~~"] {
            let source =
                format!("plain `inline`\n    indented\n{fence}rust\n**literal**\n{fence}\nend\n");
            let (expected_body, expected_code) = if base == names::AGENT_RESPONSE {
                (tau_cli_term::Color::DarkCyan, tau_cli_term::Color::Blue)
            } else {
                (tau_cli_term::Color::Grey, tau_cli_term::Color::Magenta)
            };
            let mut cache = MarkdownStreamCache::default();
            for end in source
                .char_indices()
                .filter_map(|(i, c)| (c == '\n').then_some(i + 1))
                .chain(std::iter::once(source.len()))
            {
                let streamed = markdown_streaming_block(&theme, base, &source[..end], &mut cache);
                let static_block = markdown_block(&theme, base, &source[..end]);
                let (_, body) = streamed
                    .content
                    .spans()
                    .split_last()
                    .expect("streaming progress span");
                assert_eq!(
                    normalized_spans(body),
                    normalized_spans(static_block.content.spans())
                );
            }
            let block = markdown_block(&theme, base, &source);
            assert_eq!(
                block
                    .content
                    .spans()
                    .iter()
                    .map(|s| s.text.as_str())
                    .collect::<String>(),
                source
            );
            let spans = block.content.spans();
            let body = spans
                .iter()
                .find(|s| s.text == "**literal**")
                .expect("literal fenced body");
            assert_eq!(body.style.fg, Some(expected_body));
            assert!(!body.style.bold);
            for code in [
                format!("{fence}rust"),
                fence.to_owned(),
                "`inline`".into(),
                "    indented".into(),
            ] {
                let span = spans
                    .iter()
                    .find(|s| s.text == code)
                    .expect("delimiter, inline, or indented code");
                assert_eq!(span.style.fg, Some(expected_code));
            }
        }
    }
}

fn arbitrary_markdown_source(max_chars: usize) -> impl Strategy<Value = String> {
    prop::collection::vec(any::<char>(), 0..=max_chars)
        .prop_map(|characters| characters.into_iter().collect())
}

fn delimiter_heavy_markdown_source(max_tokens: usize) -> impl Strategy<Value = String> {
    prop::collection::vec(
        prop_oneof![
            Just(" "),
            Just("\t"),
            Just("\n"),
            Just("*"),
            Just("**"),
            Just("***"),
            Just("****"),
            Just("_"),
            Just("__"),
            Just("~~"),
            Just("`"),
            Just("```"),
            Just("~~~"),
            Just("\\"),
            Just("["),
            Just("]"),
            Just("("),
            Just(")"),
            Just("<"),
            Just(">"),
            Just("|"),
            Just("#"),
            Just("- "),
            Just("---"),
            Just(":---:"),
            Just("| heading | value |\n| --- | :---: |\n| cell | row |\n"),
            Just("https://example.test/path"),
            Just("é"),
        ],
        0..=max_tokens,
    )
    .prop_map(|tokens| tokens.concat())
}

fn parse_heavy_fuzz_cases(value: Option<&str>) -> Result<u32, String> {
    let Some(value) = value else {
        return Ok(1_000);
    };
    let cases = value
        .parse()
        .map_err(|_| "TAU_MARKDOWN_FUZZ_CASES must be a positive u32".to_owned())?;
    if cases == 0 {
        return Err("TAU_MARKDOWN_FUZZ_CASES must be a positive u32".to_owned());
    }
    Ok(cases)
}

fn heavy_fuzz_cases() -> Result<u32, String> {
    match std::env::var("TAU_MARKDOWN_FUZZ_CASES") {
        Ok(value) => parse_heavy_fuzz_cases(Some(&value)),
        Err(VarError::NotPresent) => parse_heavy_fuzz_cases(None),
        Err(VarError::NotUnicode(_)) => {
            Err("TAU_MARKDOWN_FUZZ_CASES must be valid Unicode".to_owned())
        }
    }
}

fn normalized_spans(
    spans: &[tau_cli_term::Span],
) -> Vec<(String, tau_cli_term::Style, Option<std::sync::Arc<str>>)> {
    let mut normalized: Vec<(String, tau_cli_term::Style, Option<std::sync::Arc<str>>)> =
        Vec::new();
    for span in spans {
        if let Some((text, style, hyperlink)) = normalized.last_mut()
            && *style == span.style
            && *hyperlink == span.hyperlink
        {
            text.push_str(&span.text);
        } else {
            normalized.push((span.text.clone(), span.style, span.hyperlink.clone()));
        }
    }
    normalized
}

/// Returns the terminal display columns occupied by unescaped structural pipes.
fn table_pipe_display_columns(line: &str) -> Vec<usize> {
    line.char_indices()
        .filter_map(|(index, character)| (character == '|').then_some(index))
        .map(|index| tau_term_screen::display_width(&line[..index]))
        .collect()
}

/// Ensures each projected row keeps every structural pipe in the same columns.
fn assert_table_pipe_columns_align(text: &str) {
    let mut rows = text.lines();
    let expected = table_pipe_display_columns(rows.next().expect("table header"));
    for row in rows {
        assert_eq!(
            table_pipe_display_columns(row),
            expected,
            "unaligned table row: {row:?}"
        );
    }
}

fn assert_markdown_rendering_property(
    theme: &tau_themes::Theme,
    source: &str,
) -> Result<(), TestCaseError> {
    let _ = markdown_block(theme, names::AGENT_RESPONSE, source);

    let mut cache = MarkdownStreamCache::default();
    for end in source
        .char_indices()
        .map(|(index, character)| index + character.len_utf8())
    {
        let _ = markdown_streaming_block(theme, names::AGENT_RESPONSE, &source[..end], &mut cache);
    }

    let completed = format!("{source}\n\n");
    let static_block = markdown_block(theme, names::AGENT_RESPONSE, &completed);
    let streaming_block =
        markdown_streaming_block(theme, names::AGENT_RESPONSE, &completed, &mut cache);
    let static_spans = static_block.content.spans();
    let streaming_spans = streaming_block.content.spans();
    let Some((progress, streaming_body)) = streaming_spans.split_last() else {
        return Err(TestCaseError::fail(
            "streaming rendering must include progress",
        ));
    };
    prop_assert_eq!(
        normalized_spans(streaming_body),
        normalized_spans(static_spans)
    );
    prop_assert_eq!(&progress.text, tau_proto::PROGRESS_INDICATOR_TEXT);
    prop_assert_eq!(
        progress.style,
        tau_cli_term::Style {
            fg: Some(tau_cli_term::Color::Cyan),
            ..tau_cli_term::Style::default()
        }
    );
    prop_assert_eq!(&progress.hyperlink, &None);
    Ok(())
}

/// Rejects invalid local fuzz-depth overrides before creating the heavy runner,
/// so a typo cannot silently select a different stress workload.
#[test]
fn markdown_heavy_fuzz_cases_reject_invalid_values() {
    assert_eq!(parse_heavy_fuzz_cases(None), Ok(1_000));
    assert_eq!(parse_heavy_fuzz_cases(Some("42")), Ok(42));
    assert!(parse_heavy_fuzz_cases(Some("0")).is_err());
    assert!(parse_heavy_fuzz_cases(Some("many")).is_err());
    assert!(parse_heavy_fuzz_cases(Some("4294967296")).is_err());
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        max_shrink_iters: 0,
        .. ProptestConfig::default()
    })]

    /// Exercises arbitrary bounded Unicode through static and append-only
    /// Markdown rendering, ensuring malformed text cannot panic and sealed
    /// streaming output retains its static rendering before the progress marker.
    #[test]
    fn arbitrary_markdown_rendering_is_panic_free(source in arbitrary_markdown_source(96)) {
        let theme = markdown_test_theme();
        assert_markdown_rendering_property(&theme, &source)?;
    }

    /// Targets the delimiter combinations that drive the Markdown-lite parser,
    /// guarding against malformed runs, escapes, links, fences, and tables
    /// panicking in either static or streaming rendering.
    #[test]
    fn delimiter_heavy_markdown_rendering_is_panic_free(
        source in delimiter_heavy_markdown_source(128)
    ) {
        let theme = markdown_test_theme();
        assert_markdown_rendering_property(&theme, &source)?;
    }
}

/// Runs a deeper reusable fuzz workload over both arbitrary Unicode and
/// delimiter-heavy Markdown. Ordinary nextest and selfci runs compile this
/// ignored test but do not execute it; run
/// `TAU_MARKDOWN_FUZZ_CASES=20000 cargo test -p dpc-tau-cli
/// markdown_heavy_fuzz_harness -- --ignored` locally when deliberately
/// stress-testing the renderer. The default is 1,000 cases.
#[test]
#[ignore = "heavy Markdown fuzz workload is compile-only in ordinary CI"]
fn markdown_heavy_fuzz_harness() {
    let strategy = prop_oneof![
        arbitrary_markdown_source(256),
        delimiter_heavy_markdown_source(384),
    ];
    let mut runner = TestRunner::new(ProptestConfig {
        cases: heavy_fuzz_cases().expect("TAU_MARKDOWN_FUZZ_CASES must be valid and positive"),
        max_shrink_iters: 0,
        failure_persistence: None,
        ..ProptestConfig::default()
    });
    let theme = markdown_test_theme();

    runner
        .run(&strategy, |source| {
            assert_markdown_rendering_property(&theme, &source)
        })
        .expect("heavy Markdown fuzz workload must preserve static and streaming rendering");
}

/// Markdown links keep only their labels while inline, autolink, bare,
/// multiple, and Unicode forms carry their exact destinations as OSC 8
/// metadata.
#[test]
fn markdown_links_render_labels_and_targets() {
    let theme = markdown_test_theme();
    let block = markdown_block(
        &theme,
        names::AGENT_RESPONSE,
        "See [docs](https://example.test/a) and <https://例.test/路> or https://two.test/x.",
    );

    assert_eq!(
        rendered_text(&block),
        "See docs and https://例.test/路 or https://two.test/x."
    );
    let links: Vec<_> = block
        .content
        .spans()
        .iter()
        .filter_map(|span| {
            span.hyperlink
                .as_deref()
                .map(|target| (span.text.as_str(), target))
        })
        .collect();
    assert_eq!(
        links,
        [
            ("docs", "https://example.test/a"),
            ("https://例.test/路", "https://例.test/路"),
            ("https://two.test/x", "https://two.test/x"),
        ]
    );
    let docs = block
        .content
        .spans()
        .iter()
        .find(|span| span.text == "docs")
        .expect("link label span");
    assert!(docs.style.bold);
    assert_eq!(docs.style.fg, Some(tau_cli_term::Color::Red));
    assert_eq!(
        docs.style.bg,
        Some(tau_cli_term::Color::Rgb {
            r: 0x10,
            g: 0x10,
            b: 0x10,
        })
    );
}

/// Links nested in supported emphasis delimiters retain both the surrounding
/// semantic style and their exact sanitized OSC 8 targets.
#[test]
fn markdown_links_compose_with_surrounding_inline_styles() {
    let theme = markdown_test_theme();
    let block = markdown_block(
        &theme,
        names::AGENT_RESPONSE,
        "**https://strong.test/x** _[label](https://emphasis.test/y)_ \
         ~~<https://strike.test/z>~~ ***https://both.test/q***",
    );
    let linked: Vec<_> = block
        .content
        .spans()
        .iter()
        .filter_map(|span| {
            span.hyperlink.as_deref().map(|target| {
                (
                    span.text.as_str(),
                    target,
                    span.style.bold,
                    span.style.italic,
                    span.style.strikethrough,
                )
            })
        })
        .collect();

    assert_eq!(
        rendered_text(&block),
        "**https://strong.test/x** _label_ ~~https://strike.test/z~~ \
         ***https://both.test/q***"
    );
    assert_eq!(
        linked,
        [
            (
                "https://strong.test/x",
                "https://strong.test/x",
                true,
                false,
                false,
            ),
            ("label", "https://emphasis.test/y", true, true, false,),
            (
                "https://strike.test/z",
                "https://strike.test/z",
                true,
                false,
                true,
            ),
            (
                "https://both.test/q",
                "https://both.test/q",
                true,
                true,
                false,
            ),
        ]
    );
    let strong_link = block
        .content
        .spans()
        .iter()
        .find(|span| span.hyperlink.as_deref() == Some("https://strong.test/x"))
        .expect("strong nested link");
    assert!(strong_link.style.underline);
    let strike_link = block
        .content
        .spans()
        .iter()
        .find(|span| span.hyperlink.as_deref() == Some("https://strike.test/z"))
        .expect("strikethrough nested link");
    assert_eq!(strike_link.style.fg, Some(tau_cli_term::Color::Red));
}

/// Bare URL paths keep their markers; only a trailing run can close emphasis.
#[test]
fn markdown_bare_urls_keep_internal_emphasis_markers() {
    let theme = markdown_test_theme();
    for (source, visible, target, italic, strong, strike) in [
        (
            "_see https://x.test/_static/file now_ outside",
            "_see https://x.test/_static/file now_ outside",
            "https://x.test/_static/file",
            true,
            false,
            false,
        ),
        (
            "_see <https://x.test/_static/file> now_ outside",
            "_see https://x.test/_static/file now_ outside",
            "https://x.test/_static/file",
            true,
            false,
            false,
        ),
        (
            "_see https://x.test/_static/file_ outside?",
            "_see https://x.test/_static/file_ outside?",
            "https://x.test/_static/file",
            true,
            false,
            false,
        ),
        (
            r"_see https://x.test/a\_ now_ outside",
            r"_see https://x.test/a\_ now_ outside",
            r"https://x.test/a\_",
            true,
            false,
            false,
        ),
        (
            "https://x.test/_static/file_ outside",
            "https://x.test/_static/file_ outside",
            "https://x.test/_static/file_",
            false,
            false,
            false,
        ),
        (
            "_https://x.test/a_ outside",
            "_https://x.test/a_ outside",
            "https://x.test/a",
            true,
            false,
            false,
        ),
        (
            "**https://strong.test/x**y**. outside",
            "**https://strong.test/x**y**. outside",
            "https://strong.test/x**y",
            false,
            true,
            false,
        ),
        (
            "***https://both.test/q*** outside",
            "***https://both.test/q*** outside",
            "https://both.test/q",
            true,
            true,
            false,
        ),
        (
            "~~https://strike.test/a~~b~~ outside",
            "~~https://strike.test/a~~b~~ outside",
            "https://strike.test/a~~b",
            false,
            false,
            true,
        ),
    ] {
        let block = markdown_block(&theme, names::AGENT_RESPONSE, source);
        assert_eq!(rendered_text(&block), visible, "{source}");
        let spans = block.content.spans();
        let linked: Vec<_> = spans
            .iter()
            .filter(|span| span.hyperlink.is_some())
            .collect();
        assert_eq!(linked.len(), 1, "{source}");
        assert_eq!(linked[0].hyperlink.as_deref(), Some(target), "{source}");
        assert_eq!(linked[0].text, target, "{source}");
        let outside = visible.rfind(" outside").expect("plain suffix");
        let styled_end = visible[..outside].trim_end_matches('.').len();
        let mut offset = 0;
        for span in spans {
            for ch in span.text.chars() {
                let inside = offset < styled_end;
                assert_eq!(span.style.italic, inside && italic, "{source}: {span:?}");
                assert_eq!(span.style.underline, inside && strong, "{source}: {span:?}");
                assert_eq!(
                    span.style.strikethrough,
                    inside && strike,
                    "{source}: {span:?}"
                );
                offset += ch.len_utf8();
            }
        }
    }
}

/// Opaque code and escapes retain their independent semantic styles inside
/// headings and emphasis, without exposing their contents as links.
#[test]
fn markdown_nested_code_and_escapes_keep_semantic_styles() {
    let theme = markdown_test_theme();
    for (open, close) in [
        ("### ", ""),
        ("**", "**"),
        ("_", "_"),
        ("***", "***"),
        ("~~", "~~"),
    ] {
        let source = format!("{open}`https://not-a-link.test` \\*{close}\n");
        let block = markdown_block(&theme, names::AGENT_RESPONSE, &source);
        assert_eq!(rendered_text(&block), source);
        let spans = block.content.spans();
        assert!(spans.iter().all(|span| span.hyperlink.is_none()));
        for (text, background) in [
            (
                "`https://not-a-link.test`",
                tau_cli_term::Color::Rgb {
                    r: 17,
                    g: 17,
                    b: 17,
                },
            ),
            (
                "\\*",
                tau_cli_term::Color::Rgb {
                    r: 34,
                    g: 34,
                    b: 34,
                },
            ),
        ] {
            let span = spans
                .iter()
                .find(|span| span.text == text)
                .expect("opaque span");
            assert_eq!(span.style.bg, Some(background));
        }
        assert_markdown_rendering_property(&theme, &source).expect("streaming matches final");
    }
}

/// Heading links use the same visible labels, URL fallback, and OSC 8 metadata
/// as prose while retaining heading styling, including the originally reported
/// label.
#[test]
fn markdown_heading_links_render_with_and_without_osc8() {
    let theme = markdown_test_theme();
    let target = "https://github.com/blader/humanizer/blob/main/SKILL.md";
    let label = "blader/humanizer — SKILL.md";
    for level in 1..=6 {
        let prefix = "#".repeat(level);
        let source =
            format!("{prefix} 1. [{label}]({target}) <https://auto.test> https://bare.test");
        for osc8 in [true, false] {
            let block = markdown_block_with_osc8(&theme, names::AGENT_RESPONSE, &source, osc8);
            let visible_label = if osc8 {
                label.to_owned()
            } else {
                format!("{label} ({target})")
            };
            assert_eq!(
                rendered_text(&block),
                format!("{prefix} 1. {visible_label} https://auto.test https://bare.test")
            );
            for text in [&visible_label, "https://auto.test", "https://bare.test"] {
                let span = block
                    .content
                    .spans()
                    .iter()
                    .find(|span| span.text == text)
                    .expect("heading link");
                assert!(span.style.bold && span.style.underline);
            }
            let targets: Vec<_> = block
                .content
                .spans()
                .iter()
                .filter_map(|span| span.hyperlink.as_deref())
                .collect();
            assert_eq!(
                targets,
                if osc8 {
                    vec![target, "https://auto.test", "https://bare.test"]
                } else {
                    vec![]
                }
            );
        }
    }
}

/// Completing a streamed heading activates inline parsing; incomplete chunks
/// stay literal and subsequent cached renders agree with final rendering.
#[test]
fn live_stream_heading_inline_syntax_matches_final_rendering() {
    let theme = markdown_test_theme();
    let source = "### 1. [blader/humanizer — SKILL.md](https://github.com/blader/humanizer/blob/main/SKILL.md) _emphasis_ ~~strike~~ `https://code.test` \\*\n";
    for osc8 in [true, false] {
        let mut cache = MarkdownStreamCache::default();
        for end in source
            .char_indices()
            .map(|(index, ch)| index + ch.len_utf8())
        {
            let block = markdown_streaming_block_with_osc8(
                &theme,
                names::AGENT_RESPONSE,
                &source[..end],
                &mut cache,
                MarkdownStreamUpdate::Append,
                osc8,
            );
            let (_, body) = block.content.spans().split_last().expect("progress");
            if end < source.len() {
                assert!(body.iter().all(|span| span.hyperlink.is_none()));
                let incomplete = body.first().expect("literal incomplete heading");
                assert_eq!(incomplete.text, source[..end]);
                assert!(!incomplete.style.bold && !incomplete.style.italic);
            } else {
                let finalized =
                    markdown_block_with_osc8(&theme, names::AGENT_RESPONSE, source, osc8);
                assert_eq!(
                    normalized_spans(body),
                    normalized_spans(finalized.content.spans())
                );
                assert!(
                    body.iter()
                        .any(|span| span.text == "_emphasis_" && span.style.italic)
                );
                assert!(
                    body.iter()
                        .any(|span| span.text == "~~strike~~" && span.style.strikethrough)
                );
            }
        }
        let cached = markdown_streaming_block_with_osc8(
            &theme,
            names::AGENT_RESPONSE,
            source,
            &mut cache,
            MarkdownStreamUpdate::Append,
            osc8,
        );
        let (_, body) = cached.content.spans().split_last().expect("progress");
        let finalized = markdown_block_with_osc8(&theme, names::AGENT_RESPONSE, source, osc8);
        assert_eq!(
            normalized_spans(body),
            normalized_spans(finalized.content.spans())
        );
    }
}

/// Style delimiters inside a code span stay opaque to the outer delimiter
/// matcher, so they cannot expose a later URL as a link.
#[test]
fn markdown_outer_style_skips_code_delimiters() {
    let theme = markdown_test_theme();
    let source = "**`code https://not-a-link.test ** tail`**";
    let block = markdown_block(&theme, names::AGENT_RESPONSE, source);

    assert_eq!(rendered_text(&block), source);
    assert!(
        block
            .content
            .spans()
            .iter()
            .all(|span| span.hyperlink.is_none())
    );
}

/// Style delimiters inside an explicit link target stay opaque, preserving one
/// complete label hyperlink instead of exposing a partial bare URL.
#[test]
fn markdown_outer_style_skips_explicit_link_target_delimiters() {
    let theme = markdown_test_theme();
    let block = markdown_block(
        &theme,
        names::AGENT_RESPONSE,
        "**[label](https://example.test/a**b)**",
    );
    let links: Vec<_> = block
        .content
        .spans()
        .iter()
        .filter_map(|span| {
            span.hyperlink
                .as_deref()
                .map(|target| (span.text.as_str(), target))
        })
        .collect();

    assert_eq!(links, [("label", "https://example.test/a**b")]);
}

/// Disabling OSC 8 on a nested explicit link retains its enclosing style while
/// exposing the target exactly once for terminal URL detection.
#[test]
fn markdown_nested_explicit_link_exposes_target_without_osc8() {
    let theme = markdown_test_theme();
    let block = markdown_block_with_osc8(
        &theme,
        names::AGENT_RESPONSE,
        "**[label](https://example.test/x)**",
        false,
    );

    assert_eq!(rendered_text(&block), "**label (https://example.test/x)**");
    let label = block
        .content
        .spans()
        .iter()
        .find(|span| span.text.contains("label"))
        .expect("visible nested link");
    assert!(label.style.underline);
    assert!(label.hyperlink.is_none());
}

/// Disabling OSC 8 exposes the destination for terminal URL detection, removes
/// hyperlink metadata, and leaves malformed or escaped syntax literal.
#[test]
fn markdown_links_can_disable_osc8_and_leave_invalid_syntax_literal() {
    let theme = markdown_test_theme();
    let block = markdown_block_with_osc8(
        &theme,
        names::AGENT_RESPONSE,
        "[label](https://example.test) [broken](target \\[escaped](url)",
        false,
    );

    assert_eq!(
        rendered_text(&block),
        "label (https://example.test) [broken](target \\[escaped](url)"
    );
    assert!(
        block
            .content
            .spans()
            .iter()
            .all(|span| span.hyperlink.is_none())
    );
}

/// Angle-delimited link destinations preserve reserved URL parentheses while
/// producing the exact canonical target in OSC 8 metadata.
#[test]
fn markdown_angle_link_destination_preserves_exact_parentheses() {
    let theme = markdown_test_theme();
    let target = "https://example.test/a)b(c";
    let source = format!("[label](<{target}>)");
    let block = markdown_block_with_osc8(&theme, names::AGENT_RESPONSE, &source, true);
    assert_eq!(rendered_text(&block), "label");
    assert_eq!(
        block
            .content
            .spans()
            .iter()
            .find_map(|span| span.hyperlink.as_deref()),
        Some(target)
    );
}

/// An incomplete angle destination must not make the label clickable, even
/// when a URL inside the destination is independently recognized.
#[test]
fn markdown_angle_link_rejects_empty_and_malformed_destinations() {
    let theme = markdown_test_theme();
    for source in [
        "[label](<>)",
        "[label](<https://example.com)",
        "[label](<https://example.com/a)b>",
        "[label](<https://example.com/a>b)",
        "[label](<a b>)",
    ] {
        let block = markdown_block_with_osc8(&theme, names::AGENT_RESPONSE, source, true);
        assert!(rendered_text(&block).starts_with("[label]("), "{source}");
        assert!(
            block
                .content
                .spans()
                .iter()
                .any(|span| span.text.contains("label") && span.hyperlink.is_none()),
            "{source}"
        );
        if source == "[label](<https://example.com/a>b)" {
            assert_eq!(
                block
                    .content
                    .spans()
                    .iter()
                    .find_map(|span| span.hyperlink.as_deref()),
                Some("https://example.com/a")
            );
        }
    }
}

/// Bare URLs require token boundaries and useful bodies, while autolinks reject
/// whitespace instead of turning malformed angle-bracket text into a link.
#[test]
fn markdown_url_recognition_rejects_malformed_and_embedded_forms() {
    let theme = markdown_test_theme();
    let source = "abchttps://host http:// <https://host path> (https://valid.test/x)";
    let block = markdown_block(&theme, names::AGENT_RESPONSE, source);

    assert_eq!(rendered_text(&block), source);
    let links: Vec<_> = block
        .content
        .spans()
        .iter()
        .filter_map(|span| span.hyperlink.as_deref())
        .collect();
    assert_eq!(links, ["https://valid.test/x"]);
}

/// A failed opener doesn't establish a URL boundary in the surrounding prose.
#[test]
fn failed_style_before_url_preserves_inner_delimiters() {
    let theme = markdown_test_theme();
    for (source, inner) in [
        ("~~https://example.com/a~~b~~c", "~~b~~"),
        ("_https://example.com/_a_/", "_a_"),
    ] {
        let block = markdown_block(&theme, names::AGENT_RESPONSE, source);
        assert_eq!(rendered_text(&block), source);
        let styled = block
            .content
            .spans()
            .iter()
            .find(|span| span.text == inner)
            .expect("inner style");
        assert_eq!(styled.style.strikethrough, inner.starts_with('~'));
        assert_eq!(styled.style.italic, inner.starts_with('_'));
        assert!(
            block
                .content
                .spans()
                .iter()
                .all(|span| span.hyperlink.is_none())
        );
    }
}

/// After the first opener fails, inline code can cross the tentative URL
/// boundary and expose a closer hidden by a different pair of backticks.
#[test]
fn failed_style_before_url_allows_code_across_url_boundary() {
    let source = "~~https://a~~b` `~~`";
    let block = markdown_block(&markdown_test_theme(), names::AGENT_RESPONSE, source);
    assert_eq!(rendered_text(&block), source);
    assert!(
        block
            .content
            .spans()
            .iter()
            .any(|span| span.text == "~~b" && span.style.strikethrough)
    );
}

/// A bare URL inside an outer style uses that style's local boundaries and
/// cannot scan through the closing delimiter into following transcript text.
#[test]
fn markdown_nested_bare_url_stays_inside_outer_style_range() {
    let theme = markdown_test_theme();
    let source = "**x https://inside.test/a** outside";
    let block = markdown_block(&theme, names::AGENT_RESPONSE, source);
    let links: Vec<_> = block
        .content
        .spans()
        .iter()
        .filter_map(|span| {
            span.hyperlink
                .as_deref()
                .map(|target| (span.text.as_str(), target))
        })
        .collect();

    assert_eq!(rendered_text(&block), source);
    assert_eq!(links, [("https://inside.test/a", "https://inside.test/a")]);
}

/// A control character outside a styled range invalidates the preceding
/// unbounded URL, but not the local URL delimited by strong markers.
#[test]
fn markdown_nested_bare_url_ignores_control_beyond_its_range() {
    let theme = markdown_test_theme();
    let source = "http://a**https://nested.test/x**\u{0001}";
    let block = markdown_block(&theme, names::AGENT_RESPONSE, source);
    let links: Vec<_> = block
        .content
        .spans()
        .iter()
        .filter_map(|span| span.hyperlink.as_deref())
        .collect();

    assert_eq!(rendered_text(&block), source);
    assert_eq!(links, ["https://nested.test/x"]);
}

/// Link metadata survives narrow wrapping and never extends to surrounding
/// text.
#[test]
fn markdown_link_boundaries_survive_wrapping() {
    let theme = markdown_test_theme();
    let block = markdown_block(
        &theme,
        names::AGENT_RESPONSE,
        "a [long label](https://example.test) z",
    );
    let lines = tau_term_screen::layout_lines()
        .content(&block.content)
        .width(4)
        .call();
    let linked: String = lines
        .iter()
        .flatten()
        .filter(|cell| cell.hyperlink.is_some())
        .map(|cell| cell.ch)
        .collect();

    assert_eq!(linked, "long label");
    let unlinked: String = lines
        .iter()
        .flatten()
        .filter(|cell| cell.hyperlink.is_none())
        .map(|cell| cell.ch)
        .collect();
    assert_eq!(unlinked, "a  z");
}

/// A linked wide grapheme replaced at terminal width one retains its target.
#[test]
fn markdown_unicode_link_survives_one_column_layout() {
    let theme = markdown_test_theme();
    let block = markdown_block(
        &theme,
        names::AGENT_RESPONSE,
        "[界](https://example.test/wide)",
    );
    let lines = tau_term_screen::layout_lines()
        .content(&block.content)
        .width(1)
        .call();

    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0][0].ch, '�');
    assert_eq!(
        lines[0][0].hyperlink.as_deref(),
        Some("https://example.test/wide")
    );
}

fn rendered_text(block: &tau_cli_term::StyledBlock) -> String {
    block
        .content
        .spans()
        .iter()
        .map(|span| {
            span.table.as_ref().map_or_else(
                || span.text.clone(),
                |table| {
                    table
                        .project(65535, 0)
                        .unwrap_or_else(|| table.fallback.clone())
                        .spans()
                        .iter()
                        .map(|span| span.text.as_str())
                        .collect::<String>()
                },
            )
        })
        .collect()
}

/// Long prose tables exceed the old logical-width cutoff but fit their pane,
/// including headers, styled text, Unicode, and hard-wrapped hyperlink labels.
#[test]
fn prose_tables_wrap_at_pane_width_without_changing_source() {
    let theme = markdown_test_theme();
    let mut source = "| Candidate external variable | Why investigate it | Useful distinguishing test |\n| --- | --- | --- |\n".to_owned();
    for candidate in [
        "DNS resolver/filtering",
        "VPN/filter/profile/proxy",
        "Network switching/stale state",
        "Discovery service/peer publication",
        "App/OS/resolver",
        "IPv6/NAT64",
    ] {
        writeln!(&mut source,
            "| **{candidate}** | A long explanation containing several ordinary words repeated to exercise the wide prose column and its whitespace boundaries. [clickable-label-with-more-than-one-fragment](https://example.test/long?query=value) | Try switching the network and compare results with 中 👨‍👩‍👧‍👦 e\u{301} plus https://example.test/an-extremely-long-token-with-query?first=one&second=two |"
        ).expect("write source fixture");
    }
    for osc8 in [false, true] {
        let block = markdown_block_with_osc8(&theme, names::AGENT_RESPONSE, &source, osc8);
        // Plain-text consumers still see the exact stored source, not the grid.
        assert_eq!(
            block
                .content
                .spans()
                .iter()
                .map(|span| span.text.as_str())
                .collect::<String>(),
            source
        );
        let table = block.content.spans()[0]
            .table
            .as_ref()
            .expect("semantic table");
        for width in [120, 80, 48, 20] {
            let projected = table.project(width, 0).expect("minimum grid fits");
            let visible = projected
                .spans()
                .iter()
                .map(|span| span.text.as_str())
                .collect::<String>();
            assert!(
                visible
                    .lines()
                    .all(|line| tau_term_screen::display_width(line) <= width)
            );
            assert_table_pipe_columns_align(&visible);
            assert!(visible.lines().count() > 8, "headers and cells must wrap");
            let cells = tau_term_screen::layout_block(&block, width);
            let linked_label = cells
                .iter()
                .flatten()
                .filter(|cell| {
                    cell.hyperlink.as_deref() == Some("https://example.test/long?query=value")
                })
                .map(|cell| cell.ch)
                .collect::<String>();
            if osc8 {
                assert_eq!(
                    linked_label,
                    "clickable-label-with-more-than-one-fragment".repeat(6)
                );
            } else {
                assert!(linked_label.is_empty());
                assert!(cells.iter().flatten().all(|cell| cell.hyperlink.is_none()));
            }
            let bold = cells
                .iter()
                .flatten()
                .filter(|cell| cell.style.underline)
                .count();
            assert!(bold > 6, "strong cells preserve their composite style");
        }
        assert!(table.project(18, 0).is_none());
    }
}

/// A long Choice label can wrap without claiming the same space as either prose
/// column. The old common cap used [26, 26, 26] columns and 19 lines at width
/// 88.
#[test]
fn markdown_table_gives_prose_the_width_a_short_choice_column_does_not_need() {
    let theme = markdown_test_theme();
    let source = concat!(
        "| Choice | When to use it | What to expect |\n",
        "| -------------------------------- | :--------------------------------------- | ---------------------------------------: |\n",
        "| virtio-fs | Use it when the guest needs fast, direct access to a live directory on the host. | Start the share with `virtiofsd` and follow the [guest setup guide](https://example.test/virtio-fs) before mounting it. |\n",
        "| virtio-9p | Use this if the VM already exposes a 9p device and you cannot change its setup. | Mount the share with `mount -t 9p` and expect slower performance when walking lots of small files. |\n",
        "| Network share | Pick this when several guests need to read the same files over a private network. | The host runs a file server, so configure authentication and check that guests can reach it. |\n",
        "| Filesystem image or selected disk image | Pick this for a snapshot that should stay independent of later edits on the host. | Use a read-only image or a separate overlay so writes stay out of the original disk image. |\n",
    );
    let block = markdown_block_with_osc8(&theme, names::SHELL_OUTPUT, source, true);
    let table = block.content.spans()[0]
        .table
        .as_ref()
        .expect("semantic table");
    let width = 88;
    let projected = table.project(width, 0).expect("minimum grid fits");
    let visible = projected
        .spans()
        .iter()
        .map(|span| span.text.as_str())
        .collect::<String>();
    assert_table_pipe_columns_align(&visible);
    let widths = visible
        .lines()
        .next()
        .expect("header row")
        .split('|')
        .filter(|cell| !cell.is_empty())
        .map(|cell| cell.len() - 2)
        .collect::<Vec<_>>();
    assert!(
        widths[0] <= 15 && widths[1] > 26 && widths[2] > 26,
        "{widths:?}"
    );
    let choice_words = visible
        .lines()
        .filter_map(|line| line.split('|').nth(1))
        .flat_map(str::split_whitespace)
        .collect::<Vec<_>>();
    assert!(
        choice_words
            .windows(2)
            .any(|words| words == ["Network", "share"])
    );
    assert!(
        visible
            .lines()
            .all(|line| tau_term_screen::display_width(line) <= width)
    );
    let rows = tau_term_screen::layout_block(&block, width);
    assert!(rows.len() < 19, "{visible}");
    assert_eq!(
        rows.iter()
            .flatten()
            .filter(|cell| cell.hyperlink.as_deref() == Some("https://example.test/virtio-fs"))
            .map(|cell| cell.ch)
            .collect::<String>(),
        "guest setup guide"
    );
}

/// Sealed streaming tables retain semantic cells, so A→B→A pane changes produce
/// the same static rows without reparsing settled prose or cached table source.
#[test]
fn streamed_and_finalized_tables_reflow_without_cache_invalidation() {
    let theme = markdown_test_theme();
    let source = "prose\n\n| Long header words | Other header |\n| --- | ---: |\n| **a longer paragraph of words** | [a-long-clickable-label](https://example.test) |\n\n";
    let mut cache = MarkdownStreamCache::default();
    for end in source
        .char_indices()
        .map(|(byte, _)| byte)
        .chain(std::iter::once(source.len()))
    {
        let _ = markdown_streaming_block(&theme, names::AGENT_RESPONSE, &source[..end], &mut cache);
    }
    let finalized = markdown_block(&theme, names::AGENT_RESPONSE, source);
    let work = cache.work_bytes;
    for width in [80, 32, 80] {
        let mut streamed =
            markdown_streaming_block(&theme, names::AGENT_RESPONSE, source, &mut cache);
        let mut spans = streamed.content.spans().to_vec();
        assert_eq!(
            spans.pop().expect("progress span").text,
            tau_proto::PROGRESS_INDICATOR_TEXT
        );
        streamed.content = tau_cli_term::StyledText::from(spans);
        assert_eq!(
            tau_term_screen::layout_block(&streamed, width),
            tau_term_screen::layout_block(&finalized, width)
        );
        assert_eq!(cache.work_bytes, work, "resize must not reparse Markdown");
    }
}

/// The intrinsic source-byte ceiling prevents inline work on giant cells,
/// independently of pane width, and preserves source rather than truncating it.
#[test]
fn giant_table_cell_stops_inline_projection_before_retention() {
    let source = format!(
        "| A | B |\n| --- | --- |\n| {} | y |\n",
        "x".repeat(TABLE_MAX_SOURCE_BYTES)
    );
    let work = table_projection_work(&source);
    assert_eq!(work.parsed_rows, 3);
    assert_eq!(work.parsed_cells, 4);
    let block = markdown_block(&markdown_test_theme(), names::SHELL_OUTPUT, &source);
    assert!(
        block
            .content
            .spans()
            .iter()
            .all(|span| span.table.is_none())
    );
    assert_eq!(rendered_text(&block), source);
}

/// Ensures non-table Markdown-lite syntax is style-only and preserves source
/// text exactly. Leading-pipe tables are covered separately because they may
/// get display-only padding.
#[test]
fn final_render_preserves_non_table_source_text() {
    let theme = markdown_test_theme();
    let block = markdown_block(
        &theme,
        names::USER_PROMPT,
        "# Title\n- **bold** and _italics_ and ~~deleted~~\n",
    );

    assert_eq!(
        rendered_text(&block),
        "# Title\n- **bold** and _italics_ and ~~deleted~~\n"
    );
}

/// Ensures headings, list markers, strong, emphasis, and strikethrough map to
/// semantic theme attributes.
#[test]
fn final_render_applies_markdown_styles() {
    let theme = markdown_test_theme();
    let block = markdown_block(
        &theme,
        names::SHELL_OUTPUT,
        "# Title\n- **bold** and _italics_ and ~~deleted~~",
    );
    let spans = block.content.spans();

    let heading = spans
        .iter()
        .find(|span| span.text == "# Title")
        .expect("expected styled markdown span");
    assert!(heading.style.underline);

    let marker = spans
        .iter()
        .find(|span| span.text == "-")
        .expect("expected styled markdown span");
    assert!(marker.style.bold);

    let strong = spans
        .iter()
        .find(|span| span.text == "**bold**")
        .expect("expected styled markdown span");
    assert!(strong.style.bold);

    let emphasis = spans
        .iter()
        .find(|span| span.text == "_italics_")
        .expect("expected styled markdown span");
    assert!(!emphasis.style.bold);
    assert!(emphasis.style.italic);

    let strikethrough = spans
        .iter()
        .find(|span| span.text == "~~deleted~~")
        .expect("expected styled markdown span");
    assert!(strikethrough.style.strikethrough);
}

#[test]
fn streaming_progress_spacing_uses_body_before_prefix() {
    let block = markdown_prefixed_streaming_block(
        &markdown_test_theme(),
        names::AGENT_RESPONSE,
        "◇",
        "line\n",
        &mut MarkdownStreamCache::default(),
    );
    assert_eq!(rendered_text(&block), "◇line\n…");
}

/// Response state markers must stay outside Markdown parsing so a first-column
/// heading keeps its structural styling in both final and streaming blocks.
#[test]
fn response_prefix_preserves_first_column_markdown_structure() {
    let theme = markdown_test_theme();
    let mut cache = MarkdownStreamCache::default();
    let blocks = [
        markdown_prefixed_block(&theme, names::AGENT_RESPONSE, "◆ ", "# heading"),
        markdown_prefixed_streaming_block(
            &theme,
            names::AGENT_RESPONSE,
            "◇ ",
            "# heading\n",
            &mut cache,
        ),
    ];

    for (block, marker) in blocks.iter().zip(["◆ ", "◇ "]) {
        let spans = block.content.spans();
        let marker = spans
            .iter()
            .find(|span| span.text == marker)
            .expect("response state marker");
        assert!(!marker.style.bold);
        assert!(!marker.style.underline);

        let heading = spans
            .iter()
            .find(|span| span.text == "# heading")
            .expect("first-column Markdown heading");
        assert!(heading.style.bold);
        assert!(heading.style.underline);
    }
}

/// Ensures reported emphasis forms map to italic and combined bold+italic
/// styling without stripping Markdown delimiters.
#[test]
fn final_render_styles_italic_and_bold_italic_emphasis() {
    let theme = markdown_test_theme();
    let source = "You can write text in **bold**, *italic*, _italic_, or ***bold italic***.";
    let block = markdown_block(&theme, names::SHELL_OUTPUT, source);
    let spans = block.content.spans();

    assert_eq!(rendered_text(&block), source);

    let bold = spans
        .iter()
        .find(|span| span.text == "**bold**")
        .expect("expected styled markdown span");
    assert!(bold.style.bold);
    assert!(!bold.style.italic);

    for text in ["*italic*", "_italic_"] {
        let italic = spans
            .iter()
            .find(|span| span.text == text)
            .expect("expected styled markdown span");
        assert!(!italic.style.bold);
        assert!(italic.style.italic);
    }

    let bold_italic = spans
        .iter()
        .find(|span| span.text == "***bold italic***")
        .expect("expected styled markdown span");
    assert!(bold_italic.style.bold);
    assert!(bold_italic.style.italic);
}

/// Prevents built-in theme overrides from turning ordinary emphasis into bold,
/// while ensuring strong emphasis still composes both modifiers in live output.
#[test]
fn builtin_themes_render_standard_emphasis_in_static_and_streaming_text() {
    let source = "plain *italic* _italic_ **bold** ***both***\n\n";
    for name in tau_themes::theme::BUILTIN_THEME_NAMES {
        let theme = tau_themes::Theme::builtin_named(name).expect("built-in theme");
        let mut cache = MarkdownStreamCache::default();
        for block in [
            markdown_block(&theme, names::USER_PROMPT, source),
            markdown_streaming_block(&theme, names::USER_PROMPT, source, &mut cache),
        ] {
            assert!(rendered_text(&block).starts_with(source));
            for (text, bold, italic) in [
                ("plain ", false, false),
                ("*italic*", false, true),
                ("_italic_", false, true),
                ("**bold**", true, false),
                ("***both***", true, true),
            ] {
                let span = block
                    .content
                    .spans()
                    .iter()
                    .find(|span| span.text == text)
                    .expect("delimiter-preserving emphasis span");
                assert_eq!(span.style.bold, bold, "{name}: {text}");
                assert_eq!(span.style.italic, italic, "{name}: {text}");
            }
        }
    }
}

/// Ensures nested ordered list markers are list markers instead of indented
/// code.
#[test]
fn nested_ordered_list_items_are_not_indented_code() {
    let theme = markdown_test_theme();
    let block = markdown_block(
        &theme,
        names::SHELL_OUTPUT,
        "1. Parent item\n   - Child bullet\n     1. Nested numbered item\n     2. Another nested numbered item\n2. Second parent item",
    );
    let spans = block.content.spans();

    for marker in ["1.", "-", "2."] {
        let span = spans
            .iter()
            .find(|span| span.text == marker)
            .unwrap_or_else(|| panic!("missing marker span {marker}"));
        assert_eq!(span.style.fg, None);
        assert_eq!(span.style.bg, None);
    }

    let nested_body = spans
        .iter()
        .find(|span| span.text.contains("Nested numbered item"))
        .expect("nested ordered item body");
    assert_eq!(nested_body.style.bg, None);
}

/// Ensures structural Markdown emphasis inherits custom user and assistant
/// foregrounds/backgrounds while adjacent text proves modifiers do not leak.
#[test]
fn structural_emphasis_preserves_transcript_base_styles() {
    let theme = markdown_test_theme();
    for (base, expected_fg) in [
        (names::USER_PROMPT, tau_cli_term::Color::Magenta),
        (names::AGENT_RESPONSE, tau_cli_term::Color::Cyan),
    ] {
        let block = markdown_block(&theme, base, "# Heading\n12. item\nplain");
        let spans = block.content.spans();
        for text in ["# Heading", "12."] {
            let span = spans
                .iter()
                .find(|span| span.text == text)
                .unwrap_or_else(|| panic!("missing structural span {text}"));
            assert_eq!(span.style.fg, Some(expected_fg));
            assert_eq!(
                span.style.bg,
                Some(tau_cli_term::Color::Rgb {
                    r: 0x10,
                    g: 0x10,
                    b: 0x10,
                })
            );
            assert!(span.style.bold);
        }
        let plain = spans
            .iter()
            .find(|span| span.text.contains(" item") && span.text.contains("plain"))
            .expect("list body and following plain text");
        assert_eq!(plain.style.fg, Some(expected_fg));
        assert!(!plain.style.bold);
        assert!(!plain.style.underline);
    }
}

/// Ensures pipe tables remain Markdown tables while cells are padded for
/// display.
#[test]
fn markdown_tables_are_padded_without_changing_cell_text() {
    let theme = markdown_test_theme();
    let block = markdown_block(
        &theme,
        names::SHELL_OUTPUT,
        "| A | Longer |\n| --- | --- |\n| one | two |\n| three | four |\n",
    );

    assert_eq!(
        rendered_text(&block),
        "| A     | Longer |\n| ----- | ------ |\n| one   | two    |\n| three | four   |\n"
    );
}

/// Ensures a pipe-shaped row with more cells ends a valid table instead of
/// invalidating its earlier rows after streaming has already rendered them.
#[test]
fn markdown_table_cell_count_mismatch_seals_prior_table() {
    let theme = markdown_test_theme();
    let source = concat!(
        "| heading | value |\n",
        "| --- | :---: |\n",
        "| cell | row |\n",
        "| mismatched | cells | here |\n",
    );
    let static_block = markdown_block(&theme, names::SHELL_OUTPUT, source);

    assert_eq!(
        rendered_text(&static_block),
        concat!(
            "| heading | value |\n",
            "| ------- | :---: |\n",
            "| cell    |  row  |\n",
            "| mismatched | cells | here |\n",
        )
    );
    assert_markdown_rendering_property(&theme, source)
        .expect("sealed streaming table must retain its static projection");
}

/// Reproduces the reported ordinary prose table, which previously fell back at
/// 80 scalar characters, and keeps its numeric-looking effort column right
/// aligned in one bounded 139-column logical table.
#[test]
fn reported_markdown_table_aligns_long_scope_and_right_effort() {
    let theme = markdown_test_theme();
    let source = concat!(
        "| Scope | NativeReasoningEffort |\n",
        "| --- | ---: |\n",
        "| Formed 7-guardian federation, connected gateway, configured/advertising FLIP, log paths, working `fman-cli` | **4–7 engineer-days** |\n",
        "| Complete FI-requested/funded liquidity and register the gateway in federation consensus | **8–15 days total** |\n",
        "| Real `cloud-fman-telemetry` collection | **+3–6 days** |\n",
        "| Throwaway demo script | **2–3 days**, but brittle |\n",
    );
    let block = markdown_block(&theme, names::SHELL_OUTPUT, source);

    assert_eq!(
        rendered_text(&block),
        concat!(
            "| Scope                                                                                                       |     NativeReasoningEffort |\n",
            "| ----------------------------------------------------------------------------------------------------------- | ------------------------: |\n",
            "| Formed 7-guardian federation, connected gateway, configured/advertising FLIP, log paths, working `fman-cli` |     **4–7 engineer-days** |\n",
            "| Complete FI-requested/funded liquidity and register the gateway in federation consensus                     |       **8–15 days total** |\n",
            "| Real `cloud-fman-telemetry` collection                                                                      |             **+3–6 days** |\n",
            "| Throwaway demo script                                                                                       | **2–3 days**, but brittle |\n",
        )
    );
    assert_table_pipe_columns_align(&rendered_text(&block));
    assert_eq!(
        tau_term_screen::display_width(
            rendered_text(&block)
                .lines()
                .next()
                .expect("reported table header")
        ),
        139
    );
}

/// Ensures table padding is not applied inside fenced code blocks.
#[test]
fn markdown_tables_inside_code_fences_are_not_padded() {
    let theme = markdown_test_theme();
    let source = "```\n| A | Longer |\n| --- | --- |\n```\n";
    let block = markdown_block(&theme, names::SHELL_OUTPUT, source);

    assert_eq!(rendered_text(&block), source);
}

/// Ensures delimiter markers select left, right, and deterministic odd-center
/// alignment while preserving their colons.
#[test]
fn markdown_table_separator_alignment_is_preserved() {
    let theme = markdown_test_theme();
    let block = markdown_block(
        &theme,
        names::SHELL_OUTPUT,
        "| Left | Right | Center |\n| :--- | ---: | :---: |\n| a | b | c |\n",
    );

    assert_eq!(
        rendered_text(&block),
        "| Left | Right | Center |\n| :--- | ----: | :----: |\n| a    |     b |   c    |\n"
    );
}

/// Ensures escaped pipes remain cell content instead of becoming separators.
#[test]
fn markdown_table_escaped_pipes_remain_cell_content() {
    let theme = markdown_test_theme();
    let block = markdown_block(
        &theme,
        names::SHELL_OUTPUT,
        "| Cell | Other |\n| --- | --- |\n| x\\|y | z |\n",
    );

    assert_eq!(
        rendered_text(&block),
        "| Cell | Other |\n| ---- | ----- |\n| x\\|y | z     |\n"
    );
}

/// Ensures pipes inside inline code spans remain cell content.
#[test]
fn markdown_table_code_span_pipes_remain_cell_content() {
    let theme = markdown_test_theme();
    let block = markdown_block(
        &theme,
        names::SHELL_OUTPUT,
        "| Cell | Other |\n| --- | --- |\n| `x|y` | z |\n",
    );

    assert_eq!(
        rendered_text(&block),
        "| Cell  | Other |\n| ----- | ----- |\n| `x|y` | z     |\n"
    );
}

/// Ensures table columns use the terminal's grapheme-aware display width rather
/// than Unicode scalar counts for CJK, emoji, and combining sequences.
#[test]
fn markdown_table_unicode_cells_align_by_display_width() {
    let theme = markdown_test_theme();
    let block = markdown_block(
        &theme,
        names::SHELL_OUTPUT,
        "| Text | Amount |\n| --- | ---: |\n| 中 | 1 |\n| 👨‍👩‍👧‍👦 | 22 |\n| e\u{301} | 333 |\n",
    );

    let rendered = rendered_text(&block);
    assert_table_pipe_columns_align(&rendered);
    assert!(
        rendered.contains("| 中   |      1 |"),
        "CJK cell receives display-column padding: {rendered:?}"
    );
}

/// Ensures table width follows the same explicit-link projection as span
/// emission for both OSC 8 modes without changing hyperlink metadata rules.
#[test]
fn markdown_table_links_measure_visible_osc8_projection() {
    let theme = markdown_test_theme();
    let source = "| Link | Value |\n| --- | ---: |\n| [label](https://example.test/target) | 1 |\n";
    let enabled = markdown_block_with_osc8(&theme, names::SHELL_OUTPUT, source, true);
    let disabled = markdown_block_with_osc8(&theme, names::SHELL_OUTPUT, source, false);

    let enabled_text = rendered_text(&enabled);
    let disabled_text = rendered_text(&disabled);
    assert_table_pipe_columns_align(&enabled_text);
    assert_table_pipe_columns_align(&disabled_text);
    assert!(enabled_text.contains("| label |"));
    assert!(disabled_text.contains("| label (https://example.test/target) |"));
    assert!(
        tau_term_screen::layout_block(&enabled, 100)
            .iter()
            .flatten()
            .any(|cell| cell.hyperlink.as_deref() == Some("https://example.test/target"))
    );
    assert!(
        disabled
            .content
            .spans()
            .iter()
            .all(|span| span.hyperlink.is_none())
    );
}

/// Ensures an explicit-link-looking sequence split by a structural pipe cannot
/// hide that pipe after table width measurement has treated it as a boundary.
#[test]
fn markdown_table_does_not_parse_links_across_structural_pipes() {
    let theme = markdown_test_theme();
    let source = "| A | B |\n| --- | --- |\n| [x | ](https://example.test) |\n";
    let block = markdown_block(&theme, names::SHELL_OUTPUT, source);
    let rendered = rendered_text(&block);

    assert!(rendered.contains("| [x  | ](https://example.test) |"));
    assert_table_pipe_columns_align(&rendered);
    assert!(
        block
            .content
            .spans()
            .iter()
            .all(|span| !(span.hyperlink.is_some() && span.text.contains("x  |"))),
        "a structural table pipe must not become part of an OSC 8 label"
    );
}

/// Ensures semantic cells retain independent inline parsing across structural
/// pipes, code, Unicode, and links, without reparsing cells at terminal resize.
#[test]
fn markdown_table_retained_cell_runs_match_complete_rendering() {
    let source = "| A | Link | Code |\n| :--- | ---: | :---: |\n| x\\|y | [中](https://example.test) | `a|b` |\n";

    let lines = source.lines().map(|line| (line, "\n")).collect::<Vec<_>>();
    let (_, projected, work) = project_table(&lines, 0).expect("valid table");
    for row in projected.rows {
        for cell in row.cells {
            let mut reparsed = Vec::new();
            parse_inline(cell.source, &mut reparsed);
            assert_eq!(cell.runs, reparsed);
        }
    }
    assert_eq!(work.parsed_rows, 3);
    assert_eq!(work.parsed_cells, 9);
}

/// Proves a large accepted table performs exactly one structural and inline
/// parse per projected row and cell without relying on elapsed-time thresholds.
#[test]
fn markdown_large_table_projects_each_cell_once() {
    // Each one-column-wide body cell contributes two canonical margins and two
    // alignment spaces. Stay just below the aggregate padding limit.
    const BODY_ROWS: usize = 80;
    let header = format!(
        "| {} |\n",
        (0..TABLE_MAX_COLUMNS)
            .map(|index| format!("H{index}"))
            .collect::<Vec<_>>()
            .join(" | ")
    );
    let separator = format!(
        "| {} |\n",
        (0..TABLE_MAX_COLUMNS)
            .map(|_| "---")
            .collect::<Vec<_>>()
            .join(" | ")
    );
    let body = format!(
        "| {} |\n",
        (0..TABLE_MAX_COLUMNS)
            .map(|_| "x")
            .collect::<Vec<_>>()
            .join(" | ")
    );
    let source = format!("{header}{separator}{}", body.repeat(BODY_ROWS));

    let work = table_projection_work(&source);
    assert_eq!(work.parsed_rows, BODY_ROWS + 2);
    assert_eq!(work.parsed_cells, (BODY_ROWS + 2) * TABLE_MAX_COLUMNS);
}

/// Ensures the logical-row bound stops inline projection at a fixed count,
/// independent of terminal width, while preserving raw fallback text.
#[test]
fn markdown_over_bound_table_stops_projection_work_early() {
    const COLUMNS: usize = 2;
    const RETAINED_ROWS: usize = TABLE_MAX_ROWS;
    const BODY_ROWS: usize = RETAINED_ROWS * 2;
    let mut source = "| A | B |\n| --- | --- |\n".to_owned();
    source.push_str(&"| x | y |\n".repeat(BODY_ROWS));

    let work = table_projection_work(&source);
    assert_eq!(work.parsed_rows, RETAINED_ROWS + 1);
    assert_eq!(work.parsed_cells, RETAINED_ROWS * COLUMNS);

    let theme = markdown_test_theme();
    let block = markdown_block(&theme, names::SHELL_OUTPUT, &source);
    assert_eq!(rendered_text(&block), source);
}

/// Ensures indented pipe-shaped text remains code and is not table-padded.
#[test]
fn indented_pipe_tables_remain_code() {
    let theme = markdown_test_theme();
    let source = "    | A | Longer |\n    | --- | --- |\n";
    let block = markdown_block(&theme, names::SHELL_OUTPUT, source);

    assert_eq!(rendered_text(&block), source);
    assert!(block.content.spans().iter().any(|span| {
        span.style.bg
            == Some(tau_cli_term::Color::Rgb {
                r: 0x11,
                g: 0x11,
                b: 0x11,
            })
    }));
}

/// Ensures ambiguous no-leading-pipe tables are left unchanged.
#[test]
fn no_leading_pipe_tables_are_left_unchanged() {
    let theme = markdown_test_theme();
    let source = "   A | Longer\n   --- | ---\n";
    let block = markdown_block(&theme, names::SHELL_OUTPUT, source);

    assert_eq!(rendered_text(&block), source);
}

/// Ensures a cell above the former scalar cutoff aligns when its final row
/// remains inside the display-column bound.
#[test]
fn table_cells_above_former_cutoff_align_inside_row_bound() {
    let theme = markdown_test_theme();
    let wide = "x".repeat(81);
    let source = format!("| A | B |\n| --- | --- |\n| {wide} | y |\n| z | q |\n");
    let block = markdown_block(&theme, names::SHELL_OUTPUT, &source);

    assert_ne!(rendered_text(&block), source);
    assert_table_pipe_columns_align(&rendered_text(&block));
}

/// Ensures tables with too many columns fall back to source text.
#[test]
fn too_many_table_columns_are_not_padded() {
    let theme = markdown_test_theme();
    let header = format!(
        "| {} |\n",
        (0..=TABLE_MAX_COLUMNS)
            .map(|_| "H")
            .collect::<Vec<_>>()
            .join(" | ")
    );
    let separator = format!(
        "| {} |\n",
        (0..=TABLE_MAX_COLUMNS)
            .map(|_| "---")
            .collect::<Vec<_>>()
            .join(" | ")
    );
    let row = format!(
        "| {} |\n",
        (0..=TABLE_MAX_COLUMNS)
            .map(|_| "x")
            .collect::<Vec<_>>()
            .join(" | ")
    );
    let source = format!("{header}{separator}{row}");
    let block = markdown_block(&theme, names::SHELL_OUTPUT, &source);

    assert_eq!(rendered_text(&block), source);
}

/// Ensures the old 240-column cutoff no longer prevents table projection.
#[test]
fn table_rows_above_old_width_cutoff_wrap_in_grid() {
    let theme = markdown_test_theme();
    let wide = "x".repeat(240);
    let source = format!("| A | B |\n| --- | --- |\n| {wide} | y |\n");
    let block = markdown_block(&theme, names::SHELL_OUTPUT, &source);

    let rows = tau_term_screen::layout_block(&block, 80);
    assert!(rows.len() > 3);
    assert!(
        rows.iter()
            .all(|row| row.last().is_some_and(|cell| cell.ch == '|'))
    );
}

/// Ensures wide and over-row-bound tables share static and streamed rendering
/// after their seal, whether the chosen layout is a wrapped grid or fallback.
#[test]
fn live_stream_wide_and_over_bound_tables_match_static_after_seal() {
    let theme = markdown_test_theme();
    let row_too_wide = "x".repeat(240);
    let width_bound_source = format!("| A | B |\n| --- | --- |\n| {row_too_wide} | y |\n\n");
    let wide_cell = "x".repeat(110);
    let mut padding_bound_source = format!("| {wide_cell} | {wide_cell} |\n| --- | --- |\n");
    let short_rows = TABLE_MAX_ROWS;
    for _ in 0..short_rows {
        padding_bound_source.push_str("| a | b |\n");
    }
    padding_bound_source.push('\n');

    for source in [width_bound_source, padding_bound_source] {
        let split = source.rfind("\n\n").expect("table seal");
        let mut cache = MarkdownStreamCache::default();
        let _ = markdown_streaming_block(
            &theme,
            names::SHELL_OUTPUT,
            &source[..split + 1],
            &mut cache,
        );
        let streamed = markdown_streaming_block(&theme, names::SHELL_OUTPUT, &source, &mut cache);
        let finalized = markdown_block(&theme, names::SHELL_OUTPUT, &source);
        for width in [40, 80, 120] {
            let mut streamed = streamed.clone();
            let mut spans = streamed.content.spans().to_vec();
            assert_eq!(
                spans.pop().expect("progress span").text,
                tau_proto::PROGRESS_INDICATOR_TEXT
            );
            streamed.content = tau_cli_term::StyledText::from(spans);
            assert_eq!(
                tau_term_screen::layout_block(&streamed, width),
                tau_term_screen::layout_block(&finalized, width)
            );
        }
    }
}

/// Ensures the generated-output ceiling falls back even when each physical
/// line can fit, without dropping or truncating source text.
#[test]
fn too_much_total_table_padding_is_not_padded() {
    let theme = markdown_test_theme();
    let wide = "x".repeat(110);
    let mut source = format!("| {wide} | {wide} |\n| --- | --- |\n");
    let short_rows = 100;
    for _ in 0..short_rows {
        source.push_str("| a | b |\n");
    }
    let block = markdown_block(&theme, names::SHELL_OUTPUT, &source);
    let table = block.content.spans()[0]
        .table
        .as_ref()
        .expect("retained table");
    let mut table = (**table).clone();
    table.max_output_bytes = 4096;
    assert!(table.project(240, 0).is_none());
    assert_eq!(
        table
            .fallback
            .spans()
            .iter()
            .map(|span| span.text.as_str())
            .collect::<String>(),
        source
    );
}

/// Ensures too many logical rows fall back before generating a grid.
#[test]
fn too_many_canonical_table_margins_are_not_padded() {
    let theme = markdown_test_theme();
    let mut source = "|abc|def|\n|---|---|\n".to_owned();
    for _ in 0..=TABLE_MAX_ROWS {
        source.push_str("|abc|def|\n");
    }

    let block = markdown_block(&theme, names::SHELL_OUTPUT, &source);
    assert_eq!(rendered_text(&block), source);
}

/// Ensures live sealed table chunks are padded once they become stable.
#[test]
fn live_stream_pads_sealed_markdown_tables() {
    let theme = markdown_test_theme();
    let mut cache = MarkdownStreamCache::default();
    let source = "| A | Longer |\n| --- | --- |\n| one | two |\n\n";
    let block = markdown_streaming_block(&theme, names::SHELL_OUTPUT, source, &mut cache);

    assert_eq!(
        rendered_text(&block),
        "| A   | Longer |\n| --- | ------ |\n| one | two    |\n\n…"
    );
}

/// Ensures streaming waits for a complete header and delimiter, then revises
/// completed rows deterministically until a blank line seals final widths.
#[test]
fn live_stream_tables_update_only_complete_lines_and_match_final_parse() {
    let theme = markdown_test_theme();
    let mut cache = MarkdownStreamCache::default();
    let header = "| A | Longer |\n";
    let delimiter = "| --- | ---: |\n";
    let body = "| one | two |\n";
    let source = format!("{header}{delimiter}{body}");

    assert_eq!(
        rendered_text(&markdown_streaming_block(
            &theme,
            names::SHELL_OUTPUT,
            header,
            &mut cache,
        )),
        format!("{header}…")
    );
    assert_eq!(
        rendered_text(&markdown_streaming_block(
            &theme,
            names::SHELL_OUTPUT,
            &format!("{header}{delimiter}"),
            &mut cache,
        )),
        "| A   | Longer |\n| --- | -----: |\n…"
    );
    assert_eq!(
        rendered_text(&markdown_streaming_block(
            &theme,
            names::SHELL_OUTPUT,
            &format!("{header}{delimiter}| one |"),
            &mut cache,
        )),
        "| A   | Longer |\n| --- | -----: |\n| one | …"
    );

    let sealed = format!("{source}\n");
    let live = markdown_streaming_block(&theme, names::SHELL_OUTPUT, &sealed, &mut cache);
    let final_block = markdown_block(&theme, names::SHELL_OUTPUT, &sealed);
    assert_eq!(
        rendered_text(&live),
        format!("{}…", rendered_text(&final_block))
    );
}

/// Proves every formerly suffix-searching recognizer has a deterministic linear
/// work bound for unmatched and mixed adversarial candidates at audit sizes.
#[test]
fn inline_recognition_work_is_linear_for_failed_candidates() {
    const SIZES: [usize; 3] = [1024, 8 * 1024, 64 * 1024];
    const WORK_PER_BYTE: usize = 32;
    let theme = markdown_test_theme();

    for size in SIZES {
        let candidates = [
            ("unmatched-link", "[".repeat(size)),
            ("unmatched-autolink", "<".repeat(size)),
            (
                "tentative-urls-with-shared-punctuation",
                format!(
                    "{}{}",
                    "~~https://a".repeat(size / 12),
                    "!".repeat(size / 12)
                ),
            ),
            (
                "tentative-urls-with-shared-escaped-close",
                format!(
                    "{}{}~~",
                    "~~https://a".repeat(size / 13),
                    "\\".repeat(2 * (size / 13) + 1)
                ),
            ),
            (
                "delimiter-runs",
                "***~~_*".repeat(size.div_ceil(7))[..size].to_owned(),
            ),
            (
                "mixed",
                "[<*_~`\\]x".repeat(size.div_ceil(9))[..size].to_owned(),
            ),
            (
                "malformed-bare-url",
                "(http:///".repeat(size.div_ceil(9))[..size].to_owned(),
            ),
            (
                "malformed-bare-urls-with-shared-punctuation",
                format!(
                    "_see {}{}",
                    "(http:///".repeat(size / 18),
                    "!".repeat(size / 2)
                ),
            ),
        ];
        for (kind, source) in candidates {
            let work = inline_recognition_work(&source);
            assert!(
                work <= WORK_PER_BYTE * size + 64,
                "{kind} at {size} bytes inspected {work} positions"
            );
            assert_eq!(
                rendered_text(&markdown_block(&theme, names::SHELL_OUTPUT, &source)),
                source,
                "{kind} must retain its raw-visible fallback"
            );
        }
    }
}

/// Ensures unmatched, escaped, identifier, and code-like delimiters do not
/// style accidentally.
#[test]
fn inline_parser_avoids_common_false_positives() {
    let theme = markdown_test_theme();
    let block = markdown_block(
        &theme,
        names::SHELL_OUTPUT,
        "foo_bar_baz \\*literal\\* \\~~deleted\\~~ `~~code~~`\n```\n~~code~~\n```\n~~open",
    );

    let spans = block.content.spans();
    for span in spans {
        assert!(!span.style.bold, "unexpected bold span: {span:?}");
        assert!(!span.style.italic, "unexpected italic span: {span:?}");
        assert!(
            !span.style.strikethrough,
            "unexpected strikethrough span: {span:?}"
        );
    }
    let escape = spans
        .iter()
        .find(|span| span.text == "\\*")
        .expect("escaped marker span");
    assert!(escape.style.bg.is_some());

    let tilde_escape = spans
        .iter()
        .find(|span| span.text == "\\~")
        .expect("escaped tilde marker span");
    assert!(tilde_escape.style.bg.is_some());

    let inline_code = spans
        .iter()
        .find(|span| span.text == "`~~code~~`")
        .expect("inline code span");
    assert!(inline_code.style.bg.is_some());
}

/// Ensures live rendering formats completed lines before a blank-line seal,
/// while still leaving the current incomplete streamed line plain.
#[test]
fn live_stream_formats_complete_lines_and_leaves_current_line_plain() {
    let theme = markdown_test_theme();
    let mut cache = MarkdownStreamCache::default();

    let block = markdown_streaming_block(&theme, names::SHELL_OUTPUT, "**bold**", &mut cache);
    let bold = block
        .content
        .spans()
        .iter()
        .find(|span| span.text == "**bold**")
        .expect("expected styled markdown span");
    assert!(!bold.style.bold);

    let block = markdown_streaming_block(&theme, names::SHELL_OUTPUT, "**bold**\nnext", &mut cache);
    let bold = block
        .content
        .spans()
        .iter()
        .find(|span| span.text == "**bold**")
        .expect("expected styled markdown span");
    assert!(bold.style.bold);
    let next = block
        .content
        .spans()
        .iter()
        .find(|span| span.text == "next")
        .expect("expected styled markdown span");
    assert!(!next.style.bold);

    let block =
        markdown_streaming_block(&theme, names::SHELL_OUTPUT, "**bold**\n\nnext", &mut cache);
    let bold = block
        .content
        .spans()
        .iter()
        .find(|span| span.text == "**bold**")
        .expect("expected styled markdown span");
    assert!(bold.style.bold);
    let next = block
        .content
        .spans()
        .iter()
        .find(|span| span.text == "next")
        .expect("expected styled markdown span");
    assert!(!next.style.bold);
}

/// Prevents malformed adjacent asterisk runs from reaching the styled-span
/// slicer with reversed bounds when static or completed streamed assistant text
/// is parsed.
#[test]
fn markdown_adjacent_asterisk_runs_preserve_text_without_panicking() {
    let theme = markdown_test_theme();
    for source in ["***", "****"] {
        let block = markdown_block(&theme, names::AGENT_RESPONSE, source);
        assert_eq!(rendered_text(&block), source);

        let mut cache = MarkdownStreamCache::default();
        let complete = format!("{source}\n");
        let block = markdown_streaming_block(&theme, names::AGENT_RESPONSE, &complete, &mut cache);
        assert_eq!(rendered_text(&block), format!("{complete}…"));
    }
}

/// Ensures the live parser applies line-level and inline Markdown-lite styling
/// to newline-terminated text even before a blank line finalizes the block.
#[test]
fn live_stream_formats_complete_lines_before_blank_line() {
    let theme = markdown_test_theme();
    let mut cache = MarkdownStreamCache::default();
    let block = markdown_streaming_block(
        &theme,
        names::SHELL_OUTPUT,
        "# Heading\n- **bold**\nplain",
        &mut cache,
    );
    let spans = block.content.spans();

    let heading = spans
        .iter()
        .find(|span| span.text == "# Heading")
        .expect("heading span");
    assert!(heading.style.underline);
    let marker = spans
        .iter()
        .find(|span| span.text == "-")
        .expect("list marker span");
    assert_eq!(marker.style.fg, None);
    let bold = spans
        .iter()
        .find(|span| span.text == "**bold**")
        .expect("bold span");
    assert!(bold.style.bold);
    let plain = spans
        .iter()
        .find(|span| span.text == "plain")
        .expect("incomplete line span");
    assert!(!plain.style.bold);
    assert!(!plain.style.underline);
}

/// A nested URL becomes clickable when its streamed line completes, while the
/// incomplete line remains governed by the existing plain-text streaming rule.
#[test]
fn live_stream_recognizes_nested_links_only_on_complete_lines() {
    let theme = markdown_test_theme();
    let mut cache = MarkdownStreamCache::default();
    let incomplete = markdown_streaming_block(
        &theme,
        names::AGENT_RESPONSE,
        "**https://example.test/incomplete**",
        &mut cache,
    );
    assert!(
        incomplete
            .content
            .spans()
            .iter()
            .all(|span| span.hyperlink.is_none())
    );

    let complete = markdown_streaming_block(
        &theme,
        names::AGENT_RESPONSE,
        "**https://example.test/incomplete**\n",
        &mut cache,
    );
    let link = complete
        .content
        .spans()
        .iter()
        .find(|span| span.hyperlink.is_some())
        .expect("completed nested link");
    assert_eq!(
        link.hyperlink.as_deref(),
        Some("https://example.test/incomplete")
    );
    assert!(link.style.bold);
}

/// Ensures a syntactically complete-looking inline marker on the final
/// no-newline line does not receive provisional streaming styles.
#[test]
fn live_stream_keeps_incomplete_current_line_plain() {
    let theme = markdown_test_theme();
    let mut cache = MarkdownStreamCache::default();
    let block = markdown_streaming_block(&theme, names::SHELL_OUTPUT, "_maybe_", &mut cache);
    let span = block
        .content
        .spans()
        .iter()
        .find(|span| span.text == "_maybe_")
        .expect("incomplete line span");

    assert!(!span.style.italic);
}

/// Ensures an opening code fence starts provisional code highlighting as soon
/// as the fence line and following code line are complete, even before a
/// closing fence or blank-line seal arrives.
#[test]
fn live_stream_highlights_unclosed_fenced_code_after_newline() {
    let theme = markdown_test_theme();
    let mut cache = MarkdownStreamCache::default();
    let block = markdown_streaming_block(
        &theme,
        names::SHELL_OUTPUT,
        "```rust\nlet x = 1;\n",
        &mut cache,
    );
    let spans = block.content.spans();
    for text in ["```rust", "let x = 1;"] {
        let span = spans
            .iter()
            .find(|span| span.text == text)
            .unwrap_or_else(|| panic!("missing code span {text}"));
        assert_eq!(
            span.style.bg,
            Some(tau_cli_term::Color::Rgb {
                r: 0x11,
                g: 0x11,
                b: 0x11,
            })
        );
    }
}

/// Documents that live tables use the same provisional padding as final
/// tables, so later wider rows can still alter earlier table display widths.
#[test]
fn live_stream_pads_complete_table_lines_before_blank_line() {
    let theme = markdown_test_theme();
    let mut cache = MarkdownStreamCache::default();
    let source = "| A | Longer |\n| --- | --- |\n| one | two |\nnext";
    let block = markdown_streaming_block(&theme, names::SHELL_OUTPUT, source, &mut cache);

    assert_eq!(
        rendered_text(&block),
        "| A   | Longer |\n| --- | ------ |\n| one | two    |\nnext …"
    );
}

/// Ensures non-append provider replacements reset the streaming cache
/// safely, including any provisional live-block parse.
#[test]
fn live_stream_cache_resets_on_replacement() {
    let theme = markdown_test_theme();
    let mut cache = MarkdownStreamCache::default();
    let _ = markdown_streaming_block(&theme, names::SHELL_OUTPUT, "*old*\n_live_\n", &mut cache);
    let block = markdown_streaming_block(&theme, names::SHELL_OUTPUT, "_new_\n\n", &mut cache);

    assert_eq!(rendered_text(&block), "_new_\n\n…");
    let emphasis = block
        .content
        .spans()
        .iter()
        .find(|span| span.text == "_new_")
        .expect("expected styled markdown span");
    assert!(!emphasis.style.bold);
    assert!(emphasis.style.italic);
}

/// Ensures a same-shape non-append replacement cannot reuse the prior
/// provisional live parse when the completed-line boundary is unchanged.
#[test]
fn live_stream_replacement_reparses_same_boundary_live_lines() {
    let theme = markdown_test_theme();
    let mut cache = MarkdownStreamCache::default();
    let _ = markdown_streaming_block(&theme, names::SHELL_OUTPUT, "*old*\n", &mut cache);
    let block = markdown_streaming_block(&theme, names::SHELL_OUTPUT, "_new_\n", &mut cache);
    let spans = block.content.spans();

    assert_eq!(rendered_text(&block), "_new_\n…");
    assert!(!spans.iter().any(|span| span.text == "*old*"));
    let emphasis = spans
        .iter()
        .find(|span| span.text == "_new_")
        .expect("replacement emphasis span");
    assert!(emphasis.style.italic);
}

/// Ensures submitted prompt prefixes keep prompt-marker semantics instead
/// of inheriting the Markdown list-marker style.
#[test]
fn prompt_marker_uses_submitted_marker_style() {
    let theme = markdown_test_theme();
    let block = markdown_prompt_block(&theme, names::USER_PROMPT, "> ".to_owned(), "- item");
    let spans = block.content.spans();

    let prompt_marker = spans
        .iter()
        .find(|span| span.text == "> ")
        .expect("expected styled markdown span");
    assert_eq!(prompt_marker.style.fg, Some(tau_cli_term::Color::Red));

    let list_marker = spans
        .iter()
        .find(|span| span.text == "-")
        .expect("expected styled markdown span");
    assert_eq!(list_marker.style.fg, Some(tau_cli_term::Color::Magenta));
}

/// Ensures the live cache carries fenced-code parser state across sealed
/// chunks split by blank lines inside the fence.
#[test]
fn live_stream_preserves_fence_state_across_blank_lines() {
    let theme = markdown_test_theme();
    let mut cache = MarkdownStreamCache::default();
    let _ = markdown_streaming_block(&theme, names::SHELL_OUTPUT, "```\n\n", &mut cache);
    let block = markdown_streaming_block(
        &theme,
        names::SHELL_OUTPUT,
        "```\n\n*not bold*\n\n",
        &mut cache,
    );
    let code = block
        .content
        .spans()
        .iter()
        .find(|span| span.text.contains("*not bold*"))
        .expect("code text span after second update");
    assert!(!code.style.bold);

    let block = markdown_streaming_block(
        &theme,
        names::SHELL_OUTPUT,
        "```\n\n*not bold*\n\n```\n\n**bold**\n\n",
        &mut cache,
    );

    let code = block
        .content
        .spans()
        .iter()
        .find(|span| span.text.contains("*not bold*"))
        .expect("code text span");
    assert!(!code.style.bold);

    let bold = block
        .content
        .spans()
        .iter()
        .find(|span| span.text == "**bold**")
        .expect("post-fence bold span");
    assert!(bold.style.bold);
}

/// Proves completed ordinary lines advance with work proportional to the newly
/// appended bytes instead of reparsing the full accumulated prefix. The fixed
/// 1 KiB chunks and doubling update counts make a quadratic regression
/// deterministic without relying on wall-clock timing.
#[test]
fn live_stream_append_work_is_linear_for_stable_lines() {
    let theme = markdown_test_theme();
    let chunk = format!("*stable* {}\n", "x".repeat(1_024 - "*stable* \n".len()));
    assert_eq!(chunk.len(), 1_024);

    let mut observations = Vec::new();
    for updates in [32, 64, 128] {
        let mut cache = MarkdownStreamCache::default();
        let mut source = String::new();
        for _ in 0..updates {
            source.push_str(&chunk);
            let streaming = markdown_streaming_block_with_osc8(
                &theme,
                names::SHELL_OUTPUT,
                &source,
                &mut cache,
                MarkdownStreamUpdate::Append,
                true,
            );
            let final_block = markdown_block(&theme, names::SHELL_OUTPUT, &source);
            let (progress, body) = streaming
                .content
                .spans()
                .split_last()
                .expect("streaming progress span");
            assert_eq!(progress.text, tau_proto::PROGRESS_INDICATOR_TEXT);
            assert_eq!(
                normalized_spans(body),
                normalized_spans(final_block.content.spans())
            );
        }
        assert!(
            cache.work_bytes <= source.len() * 3,
            "{} bytes of source caused {} bytes of parser/scanner work",
            source.len(),
            cache.work_bytes
        );
        observations.push(cache.work_bytes);
    }
    assert!(observations[1] <= observations[0] * 2 + 1_024);
    assert!(observations[2] <= observations[1] * 2 + 1_024);
}

/// Ensures an irreversibly rejected table does not keep every later
/// leading-pipe row grammar-live. A column mismatch cannot be repaired by
/// appending rows, so only the final possible header may remain in the suffix.
#[test]
fn live_stream_rejected_table_work_remains_linear() {
    let theme = markdown_test_theme();
    let row_overhead = "|  | y | z |\n".len();
    let chunk = format!("| {} | y | z |\n", "x".repeat(1_024 - row_overhead));
    assert_eq!(chunk.len(), 1_024);

    for updates in [32, 64, 128] {
        let mut cache = MarkdownStreamCache::default();
        let mut source = "| A | B |\n| --- | --- |\n".to_owned();
        let _ = markdown_streaming_block_with_osc8(
            &theme,
            names::SHELL_OUTPUT,
            &source,
            &mut cache,
            MarkdownStreamUpdate::Append,
            true,
        );
        for _ in 0..updates {
            source.push_str(&chunk);
            let _ = markdown_streaming_block_with_osc8(
                &theme,
                names::SHELL_OUTPUT,
                &source,
                &mut cache,
                MarkdownStreamUpdate::Append,
                true,
            );
        }
        assert!(
            cache.work_bytes <= source.len() * 6,
            "{} bytes of rejected table source caused {} bytes of work",
            source.len(),
            cache.work_bytes
        );
    }
}

/// An EOF table crossing the logical-row cap must stop retaining its original
/// header, without losing static fallback or a later viable table.
#[test]
fn live_stream_row_bound_table_work_remains_linear() {
    let mut source = "| A | B |\n| --- | --- |\n".to_owned();
    source.push_str(&"| x | y |\n".repeat(TABLE_MAX_ROWS - 2));
    assert_rejected_table_append_work(source);
}

/// Source bytes (not newlines or rendered width) independently make a table
/// irreversible, including when the accepted prefix is exactly at the cap.
#[test]
fn live_stream_source_bound_table_work_remains_linear() {
    let mut source = "| A | B |\n| --- | --- |\n".to_owned();
    let mut remaining = TABLE_MAX_SOURCE_BYTES - source.lines().map(str::len).sum::<usize>();
    while 0 < remaining {
        let bytes = remaining.min(1_024);
        source.push_str(&format!(
            "| {} | y |\n",
            "x".repeat(bytes - "|  | y |".len())
        ));
        remaining -= bytes;
    }
    assert_rejected_table_append_work(source);
}

/// Starts at an accepted bound, crosses it with a single witness row, and
/// measures only subsequent matching-row appends so initial table work cannot
/// hide a retained, growing suffix.
fn assert_rejected_table_append_work(mut source: String) {
    let mut nested_source = source.clone();
    let mut nested_cache = MarkdownStreamCache::default();
    nested_cache.advance_append(&nested_source);
    // A valid later table starts inside the rejected candidate, not merely
    // after an already-stabilized fallback.
    for chunk in [
        "| --- | :---: |\n",
        "| **later** | [link](https://example.test) |\n",
        "\n",
    ] {
        nested_source.push_str(chunk);
        nested_cache.advance_append(&nested_source);
        assert_live_table_parity(&nested_source, &mut nested_cache);
    }

    let mut cache = MarkdownStreamCache::default();
    cache.advance_append(&source);
    assert_live_table_parity(&source, &mut cache);
    source.push_str("| **crossing** | [link](https://example.test) |\n");
    cache.advance_append(&source);
    assert_live_table_parity(&source, &mut cache);
    let initial_work = cache.work_bytes;
    let initial_len = source.len();
    for _ in 0..256 {
        source.push_str("| x | y |\n");
        cache.advance_append(&source);
    }
    assert!(
        cache.work_bytes - initial_work <= (source.len() - initial_len) * 8,
        "post-rejection suffix work must remain linear: {} work bytes for {} appended bytes",
        cache.work_bytes - initial_work,
        source.len() - initial_len,
    );
    assert_live_table_parity(&source, &mut cache);

    // The last matching row can become a fresh header. Delimiter-shaped
    // body rows must not cause the rejected original block to be frozen whole.
    for chunk in [
        "| --- | :---: |\n",
        "| later | table |\n",
        "| --- | --- |\n",
        "| wider",
        " still | *styled* |\n",
        "\n",
    ] {
        source.push_str(chunk);
        cache.advance_append(&source);
        if source.ends_with('\n') {
            assert_live_table_parity(&source, &mut cache);
        }
    }
}

/// Compares styles/links and width-sensitive layout without the live progress
/// marker, catching premature table stabilization as well as lost source.
fn assert_live_table_parity(source: &str, cache: &mut MarkdownStreamCache) {
    let theme = markdown_test_theme();
    let mut streamed = markdown_streaming_block_with_osc8(
        &theme,
        names::SHELL_OUTPUT,
        source,
        cache,
        MarkdownStreamUpdate::Append,
        true,
    );
    let finalized = markdown_block_with_osc8(&theme, names::SHELL_OUTPUT, source, true);
    let mut spans = streamed.content.spans().to_vec();
    assert_eq!(
        spans.pop().expect("progress span").text,
        tau_proto::PROGRESS_INDICATOR_TEXT
    );
    assert_eq!(
        normalized_spans(&spans),
        normalized_spans(finalized.content.spans())
    );
    streamed.content = tau_cli_term::StyledText::from(spans);
    for width in [40, 80, 120] {
        assert_eq!(
            tau_term_screen::layout_block(&streamed, width),
            tau_term_screen::layout_block(&finalized, width)
        );
    }
}

/// Exercises every grammar dependency retained by the suffix cache and checks
/// each legal completed-line boundary against the full parser. Replacement,
/// middle insertion, and OSC 8 changes must discard prior semantic state.
#[test]
fn live_stream_suffix_transitions_match_full_parser() {
    let theme = markdown_test_theme();
    let mut cache = MarkdownStreamCache::default();
    let updates = [
        ("plain\n", MarkdownStreamUpdate::Append, true),
        ("plain\n*incomplete*", MarkdownStreamUpdate::Append, true),
        ("plain\n*incomplete*\n", MarkdownStreamUpdate::Append, true),
        (
            "plain\n*incomplete*\n\n",
            MarkdownStreamUpdate::Append,
            true,
        ),
        (
            "plain\n*incomplete*\n\n```\n[code](https://example.test)\n",
            MarkdownStreamUpdate::Append,
            true,
        ),
        (
            "plain\n*incomplete*\n\n```\n[code](https://example.test)\n```\n",
            MarkdownStreamUpdate::Append,
            true,
        ),
        (
            "| A | B |\n| :--- | ---: |\n| [x](https://x.test) | y |\n",
            MarkdownStreamUpdate::Replace,
            true,
        ),
        (
            "| A | B |\n| :--- | ---: |\n| [x](https://x.test) | y |\n| wider | z |\n",
            MarkdownStreamUpdate::Append,
            true,
        ),
        (
            "| inserted | B |\n| :--- | ---: |\n| [x](https://x.test) | y |\n",
            MarkdownStreamUpdate::Replace,
            true,
        ),
        (
            "| inserted | B |\n| :--- | ---: |\n| [x](https://x.test) | y |\n",
            MarkdownStreamUpdate::Append,
            false,
        ),
        ("", MarkdownStreamUpdate::Replace, false),
    ];

    for (source, update, osc8_links) in updates {
        let streaming = markdown_streaming_block_with_osc8(
            &theme,
            names::SHELL_OUTPUT,
            source,
            &mut cache,
            update,
            osc8_links,
        );
        let final_block = markdown_block_with_osc8(&theme, names::SHELL_OUTPUT, source, osc8_links);
        let (progress, body) = streaming
            .content
            .spans()
            .split_last()
            .expect("streaming progress span");
        assert_eq!(progress.text, tau_proto::PROGRESS_INDICATOR_TEXT);
        if !source.is_empty() && !source.ends_with('\n') {
            assert!(
                body.iter().any(|span| span.text.contains("*incomplete*")),
                "incomplete line must remain visible and plain"
            );
            continue;
        }
        assert_eq!(
            normalized_spans(body),
            normalized_spans(final_block.content.spans()),
            "source: {source:?}"
        );
    }
}

/// Measure full response block construction, including theming and links.
#[test]
#[ignore = "manual Markdown rendering benchmark"]
fn benchmark_markdown_response() {
    use std::time::Instant;
    let theme = crate::tests::cli_test_theme();
    for (kind, line) in [
        (
            "plain",
            "The worker reads the next update and checks whether the current response is complete.",
        ),
        (
            "colon",
            "Result: the worker reads the next update and checks whether the response is complete.",
        ),
        (
            "mixed",
            "Run `cargo test` again and inspect the output for any **warning** messages. Try again.",
        ),
        (
            "links",
            "See https://www.rust-lang.org/ for details, or [read the docs](https://docs.rs/).",
        ),
    ] {
        let text = format!("{line}\n").repeat(128);
        let mut samples = Vec::new();
        for run in 0..8 {
            let start = Instant::now();
            for _ in 0..100 {
                std::hint::black_box(markdown_prefixed_block(
                    &theme,
                    "agent.response",
                    "◆ ",
                    &text,
                ));
            }
            let elapsed = start.elapsed();
            if 0 < run {
                samples.push(elapsed);
            }
        }
        samples.sort();
        eprintln!("{kind}: median {:?}/block", samples[3] / 100);
    }
}
