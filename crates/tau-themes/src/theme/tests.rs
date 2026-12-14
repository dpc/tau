use super::*;

/// Every built-in separates response and prompt fence bodies from delimiters,
/// and uses distinct neutral foregrounds for code against thinking and prompt
/// prose.
#[test]
fn builtin_fenced_body_colors() {
    use crate::names;

    for builtin in BUILTIN_THEME_NAMES {
        let theme = Theme::builtin_named(builtin).expect("registered built-in theme");
        let fg = |name| theme.resolve_style(&StyleName::new(name)).fg;
        let agent_body = fg(names::MARKDOWN_CODE_BLOCK);
        let user_body = fg(names::MARKDOWN_CODE_BLOCK_USER);
        let user_code = fg(names::MARKDOWN_CODE_USER);
        let thinking_code = fg(names::MARKDOWN_CODE_THINKING);
        assert_eq!(agent_body, Some(Color::DarkCyan), "{builtin}");
        assert_eq!(
            user_body,
            Some(match *builtin {
                "tau-plain-light" => Color::DarkGrey,
                "tau-dpc" => Color::Indexed(246),
                _ => Color::Grey,
            }),
            "{builtin}"
        );
        assert_ne!(agent_body, fg(names::MARKDOWN_CODE), "{builtin}");
        assert_ne!(user_body, user_code, "{builtin}");
        for (code, prose) in [
            (user_code, fg(names::USER_PROMPT)),
            (user_code, fg(names::USER_PROMPT_QUEUED)),
            (thinking_code, fg(names::AGENT_THINKING)),
        ] {
            assert_ne!(code, prose, "{builtin}");
            assert!(
                matches!(
                    code,
                    Some(Color::DarkGrey | Color::Grey | Color::Indexed(232..=255))
                ),
                "{builtin}: expected a neutral code foreground, got {code:?}"
            );
        }
    }
}

/// Notification bodies share the message palette by default while retaining an
/// independent theme key for customization.
#[test]
fn builtin_notification_payload_colors_match_messages() {
    for builtin in BUILTIN_THEME_NAMES {
        let theme = Theme::builtin_named(builtin).expect("registered theme");
        let payload =
            theme.resolve_style(&StyleName::new(crate::names::SYSTEM_NOTIFICATION_PAYLOAD));
        let message = theme.resolve_style(&StyleName::new(crate::names::SYSTEM_INFO));
        assert_eq!(payload.fg, message.fg, "{builtin}");
        assert_eq!(payload.bg, message.bg, "{builtin}");
        assert!(!payload.italic, "{builtin}");
    }
}

/// Built-ins must expose visible quota capacity and retain each existing pacing
/// foreground rather than making the background redefine the status palette.
#[test]
fn builtins_keep_quota_surface_separate_from_pacing_foregrounds() {
    use crate::names;

    for builtin in BUILTIN_THEME_NAMES {
        let theme = Theme::builtin_named(builtin).expect("registered theme");
        let surface = theme.resolve_style(&StyleName::new(names::STATUS_QUOTA));
        let light = *builtin == "tau-plain-light";
        assert_eq!(
            surface.bg,
            Some(Color::Indexed(if light { 254 } else { 236 })),
            "{builtin}"
        );
        assert_eq!(surface.fg, None);
        for (name, expected) in [
            (names::STATUS_QUOTA_UNDER, Some(Color::Green)),
            (
                names::STATUS_QUOTA_ALIGNED,
                Some(if light { Color::DarkBlue } else { Color::Blue }),
            ),
            (
                names::STATUS_QUOTA_OVER,
                Some(if light {
                    Color::DarkYellow
                } else {
                    Color::Yellow
                }),
            ),
            (
                names::STATUS_QUOTA_DANGER,
                Some(if light { Color::DarkRed } else { Color::Red }),
            ),
            (
                names::STATUS_QUOTA_UNKNOWN,
                match *builtin {
                    "tau-dpc" => Some(Color::DarkGrey),
                    "tau-plain-light" => Some(Color::Grey),
                    _ => None,
                },
            ),
        ] {
            let style = theme.resolve_style(&StyleName::new(name));
            assert_eq!(style.fg, expected, "{builtin}: {name}");
            assert_eq!(style.bg, None, "{builtin}: {name}");
        }
    }
}

/// Every built-in palette must distinguish nonfatal warnings from critical
/// notices without adding bold error emphasis.
#[test]
fn builtins_distinguish_warning_notices_from_critical_notices() {
    for builtin_name in BUILTIN_THEME_NAMES {
        let theme = Theme::builtin_named(builtin_name).expect("registered built-in theme");
        let warning = theme.resolve_style(&StyleName::new(crate::names::SYSTEM_WARNING));
        let critical = theme.resolve_style(&StyleName::new(crate::names::SYSTEM_INFO_IMPORTANT));
        assert!(
            matches!(warning.fg, Some(Color::Yellow | Color::DarkYellow)),
            "{builtin_name}"
        );
        assert!(!warning.bold, "{builtin_name}");
        assert!(
            matches!(critical.fg, Some(Color::Red | Color::DarkRed)),
            "{builtin_name}"
        );
        assert!(critical.bold, "{builtin_name}");
    }
}

/// Built-in themes must present typed internal notices consistently even when
/// their color palettes differ.
#[test]
fn builtins_italicize_internal_notices() {
    let name = crate::StyleName::new(crate::names::SYSTEM_INTERNAL_NOTICE);
    for builtin_name in BUILTIN_THEME_NAMES {
        let theme = Theme::builtin_named(builtin_name)
            .unwrap_or_else(|| panic!("registered built-in theme `{builtin_name}` must resolve"));
        assert!(theme.resolve_style(&name).italic);
    }
}

/// Ensures an empty theme is safe to use and leaves all text unstyled rather
/// than requiring callers to special-case missing theme configuration.
#[test]
fn empty_theme_resolves_to_defaults() {
    let theme = Theme::new();
    let mut text = ThemedText::new();
    let s = text.add_style("whatever");
    text.push(s, "hello");

    let resolved = theme.resolve(&text);
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].text, "hello");
    assert_eq!(resolved[0].style, ThemeStyle::default());
}

/// Ensures a registered semantic style resolves every field while partial and
/// empty definitions retain the default values for omitted fields.
#[test]
fn named_style_resolves() {
    let theme: Theme = Theme::parse(
        r#"{
                styles: {
                    prompt: {
                        fg: "green",
                        bg: "dark_blue",
                        bold: true,
                        underline: true,
                        italic: true,
                        strikethrough: true,
                    },
                    partial: { fg: "red" },
                    empty: {},
                }
            }"#,
    )
    .expect("valid theme");

    let mut text = ThemedText::new();
    let prompt = text.add_style("prompt");
    text.push(prompt, ">");

    let resolved = theme.resolve(&text);
    assert_eq!(
        resolved[0].style,
        ThemeStyle {
            fg: Some(Color::Green),
            bg: Some(Color::DarkBlue),
            bold: true,
            underline: true,
            italic: true,
            strikethrough: true,
        }
    );
    assert_eq!(
        theme.resolve_style(&StyleName::new("partial")),
        ThemeStyle {
            fg: Some(Color::Red),
            ..ThemeStyle::default()
        }
    );
    assert_eq!(
        theme.resolve_style(&StyleName::new("empty")),
        ThemeStyle::default()
    );
}

/// Ensures theme files may carry user-facing metadata without changing style
/// resolution, and that old files which omit the metadata remain valid.
#[test]
fn description_metadata_is_optional_and_parsed() {
    let described = Theme::parse(
        r#"{
                description: "Readable theme description",
                styles: {
                    prompt: { fg: "green" },
                }
            }"#,
    )
    .expect("valid described theme");
    let old_format = Theme::parse(r#"{ styles: { prompt: { fg: "green" } } }"#)
        .expect("valid undescribed theme");

    assert_eq!(described.description(), Some("Readable theme description"));
    assert_eq!(old_format.description(), None);
}

/// Ensures spans explicitly marked with the default index bypass any configured
/// theme styles and resolve to no formatting.
#[test]
fn default_idx_resolves_to_default_style() {
    let theme: Theme = Theme::parse(
        r#"{
                styles: {
                    prompt: { fg: "red" },
                }
            }"#,
    )
    .expect("valid theme");

    let mut text = ThemedText::new();
    text.push_default("plain text");

    let resolved = theme.resolve(&text);
    assert_eq!(resolved[0].style, ThemeStyle::default());
}

/// Ensures JSON5 themes can use web-style hex RGB colors for exact theme
/// tuning, not only the named ANSI color palette.
#[test]
fn hex_color_in_theme() {
    let theme: Theme = Theme::parse(
        r##"{
                styles: {
                    custom: { fg: "#ff8800", bg: "#001122" },
                }
            }"##,
    )
    .expect("valid theme");

    let mut text = ThemedText::new();
    let s = text.add_style("custom");
    text.push(s, "colored");

    let resolved = theme.resolve(&text);
    assert_eq!(
        resolved[0].style.fg,
        Some(Color::Rgb {
            r: 0xff,
            g: 0x88,
            b: 0x00
        })
    );
    assert_eq!(
        resolved[0].style.bg,
        Some(Color::Rgb {
            r: 0x00,
            g: 0x11,
            b: 0x22
        })
    );
}

/// Ensures sibling spans do not leak styles into each other and default spans
/// remain unstyled after styled siblings.
#[test]
fn multiple_spans_resolve_independently() {
    let theme: Theme = Theme::parse(
        r#"{
                styles: {
                    error: { fg: "red", bold: true },
                    muted: { fg: "dark_grey" },
                }
            }"#,
    )
    .expect("valid theme");

    let mut text = ThemedText::new();
    let error = text.add_style("error");
    let muted = text.add_style("muted");
    text.push(error, "ERROR: ");
    text.push(muted, "details here");
    text.push_default(" (ok)");

    let resolved = theme.resolve(&text);
    assert_eq!(resolved.len(), 3);

    assert_eq!(resolved[0].style.fg, Some(Color::Red));
    assert!(resolved[0].style.bold);

    assert_eq!(resolved[1].style.fg, Some(Color::DarkGrey));
    assert!(!resolved[1].style.bold);

    assert_eq!(resolved[2].style, ThemeStyle::default());
}

/// Ensures nested spans inherit unspecified attributes from outer spans while
/// allowing inner spans to override attributes they set.
#[test]
fn nested_spans_inherit_and_override_styles() {
    let theme: Theme = Theme::parse(
        r#"{
                styles: {
                    outer: { fg: "red", bg: "dark_blue", bold: true },
                    inner: { fg: "green", italic: true },
                }
            }"#,
    )
    .expect("valid theme");

    let mut text = ThemedText::new();
    let outer = text.add_style("outer");
    let inner = text.add_style("inner");
    text.push_tree(SpanTree::span(
        outer,
        vec![
            SpanTree::text("outer "),
            SpanTree::span(inner, vec![SpanTree::text("inner")]),
        ],
    ));

    let resolved = theme.resolve(&text);
    assert_eq!(resolved.len(), 2);
    assert_eq!(resolved[0].text, "outer ");
    assert_eq!(resolved[0].style.fg, Some(Color::Red));
    assert_eq!(resolved[0].style.bg, Some(Color::DarkBlue));
    assert!(resolved[0].style.bold);
    assert!(!resolved[0].style.italic);

    assert_eq!(resolved[1].text, "inner");
    assert_eq!(resolved[1].style.fg, Some(Color::Green));
    assert_eq!(resolved[1].style.bg, Some(Color::DarkBlue));
    assert!(resolved[1].style.bold);
    assert!(resolved[1].style.italic);
}

/// Ensures the default built-in theme resolves submitted user prompts to bright
/// white, keeping them distinct from terminal-default assistant text.
#[test]
fn builtin_default_theme_resolves_submitted_user_prompts_as_bright_white() {
    let theme = Theme::builtin();

    let prompt = theme.resolve_style(&StyleName::new("user.prompt"));
    assert_eq!(prompt.fg, Some(Color::White));
}

/// Built-in queue markers preserve the former compaction queue appearance.
#[test]
fn builtins_render_queue_markers_bold_cyan() {
    let marker = StyleName::new(crate::names::QUEUED_INDICATOR);
    for (builtin_name, color) in [
        ("tau-plain-dark", Color::Cyan),
        ("tau-dpc", Color::Cyan),
        ("tau-plain-light", Color::DarkCyan),
    ] {
        let theme = Theme::builtin_named(builtin_name)
            .unwrap_or_else(|| panic!("registered built-in theme `{builtin_name}` must resolve"));
        let style = theme.resolve_style(&marker);
        assert_eq!(style.fg, Some(color), "{builtin_name}");
        assert!(style.bold, "{builtin_name}");
    }
}

/// Ensures the built-in theme registry stays synchronized with name lookup and
/// does not accidentally keep removed legacy aliases selectable as built-ins.
#[test]
fn builtin_theme_names_match_lookup_registry() {
    let canonical = ["tau-plain-dark", "tau-plain-light", "tau-dpc"];
    assert_eq!(BUILTIN_THEME_NAMES, canonical);

    for name in canonical {
        assert!(
            Theme::builtin_named(name).is_some(),
            "{name} should resolve"
        );
        assert!(
            Theme::builtin_named(&name.to_ascii_uppercase()).is_some(),
            "{name} should resolve case-insensitively"
        );
    }
    for removed_alias in ["default", "dpc", "tau-light", "auto", "dark", "light"] {
        assert!(
            Theme::builtin_named(removed_alias).is_none(),
            "{removed_alias} should not resolve as a built-in"
        );
    }
}

/// Ensures every built-in theme can distinguish passive watched-agent labels
/// from active tool-call labels.
#[test]
fn builtin_watching_name_differs_from_tool_name() {
    for name in BUILTIN_THEME_NAMES {
        let theme = Theme::builtin_named(name).expect("built-in theme");
        let tool_name = theme.resolve_style(&StyleName::new(crate::names::TOOL_NAME));
        let watching_name = theme.resolve_style(&StyleName::new(crate::names::WATCHING_NAME));
        assert_ne!(
            watching_name.fg, tool_name.fg,
            "{name} should use a different foreground color for watching.name than tool.name"
        );
        assert_ne!(
            watching_name, tool_name,
            "{name} should render watching.name differently from tool.name"
        );
    }
}

/// Keeps presentation-only status rows distinct from ordinary invocations.
#[test]
fn builtin_pseudo_tool_name_has_a_distinct_foreground() {
    for name in BUILTIN_THEME_NAMES {
        let theme = Theme::builtin_named(name).expect("built-in theme");
        let tool = theme.resolve_style(&StyleName::new(crate::names::TOOL_NAME));
        let pseudo = theme.resolve_style(&StyleName::new(crate::names::PSEUDO_TOOL_NAME));
        assert!(pseudo.fg.is_some(), "{name} should style pseudo tool names");
        assert_ne!(tool.fg, pseudo.fg, "{name} should distinguish pseudo tools");
    }
}

/// Ensures every built-in gives compaction its own brown identity instead of
/// making the presentation-only row look like an ordinary tool invocation.
#[test]
fn builtin_compaction_name_is_brown_and_differs_from_tool_name() {
    for name in BUILTIN_THEME_NAMES {
        let theme = Theme::builtin_named(name).expect("built-in theme");
        let tool_name = theme.resolve_style(&StyleName::new(crate::names::TOOL_NAME));
        let compaction_name = theme.resolve_style(&StyleName::new(crate::names::COMPACTION_NAME));
        assert_ne!(
            compaction_name, tool_name,
            "{name} should render compaction.name differently from tool.name"
        );
        assert!(
            matches!(
                compaction_name.fg,
                Some(Color::DarkYellow | Color::Indexed(94))
            ),
            "{name} must default compaction.name to brown"
        );
    }
}

/// Ensures every built-in uses brown defaults for independently configurable
/// agent tools, context, cost, and inner-turn metrics.
#[test]
fn builtin_agent_status_metrics_default_to_brown() {
    for name in BUILTIN_THEME_NAMES {
        let theme = Theme::builtin_named(name).expect("built-in theme");
        for style_name in [
            crate::names::STATUS_TOOLS,
            crate::names::STATUS_CONTEXT,
            crate::names::STATUS_COST,
            crate::names::STATUS_INNER_TURNS,
        ] {
            assert_eq!(
                theme.resolve_style(&StyleName::new(style_name)).fg,
                Some(Color::DarkYellow),
                "{name} must default {style_name} to brown"
            );
        }
    }
}

/// Ensures every built-in theme keeps Markdown links visibly distinct.
#[test]
fn builtin_themes_style_markdown_links_bold_red() {
    for name in BUILTIN_THEME_NAMES {
        let theme = Theme::builtin_named(name).expect("registered built-in theme");
        let style = theme.resolve_style(&StyleName::new(crate::names::MARKDOWN_LINK));
        assert!(style.bold, "{name} Markdown links must be bold");
        assert_eq!(
            style.fg,
            Some(Color::Red),
            "{name} Markdown links must be red"
        );
    }
}

/// Ensures that the full color range of every built-in fits a 256-color
/// terminal.
#[test]
fn builtins_do_not_require_truecolor() {
    for builtin in BUILTIN_THEME_NAMES {
        let theme = Theme::builtin_named(builtin).expect("registered built-in theme");
        for (name, style) in &theme.styles {
            for color in [style.fg, style.bg] {
                assert!(
                    !matches!(color, Some(Color::Rgb { .. })),
                    "{builtin}: {name} uses truecolor ({color:?})"
                );
            }
        }
    }
}

/// Ensures every explicitly configured style in the conservative default theme
/// stays within the allowed foreground color set and does not set backgrounds,
/// except for the aligned-quota foreground, quota surface, and neutral code
/// accents.
#[test]
fn builtin_default_theme_styles_stay_palette_safe() {
    let theme = Theme::builtin();

    for (name, style) in &theme.styles {
        if name.as_str() == crate::names::STATUS_QUOTA {
            assert_eq!(style.fg, None);
            assert_eq!(style.bg, Some(Color::Indexed(236)));
            continue;
        }
        if name.as_str() == crate::names::STATUS_QUOTA_ALIGNED {
            assert_eq!(style.fg, Some(Color::Blue));
            assert!(style.bg.is_none());
            continue;
        }
        // Use the darker palette grey here instead of introducing RGB accents.
        let dark_code_accent = matches!(
            name.as_str(),
            crate::names::MARKDOWN_CODE_THINKING | crate::names::MARKDOWN_CODE_USER
        ) && style.fg == Some(Color::DarkGrey);
        assert!(
            dark_code_accent
                || matches!(
                    style.fg,
                    None | Some(Color::Yellow)
                        | Some(Color::DarkYellow)
                        | Some(Color::Cyan)
                        | Some(Color::Green)
                        | Some(Color::Red)
                        | Some(Color::White)
                        | Some(Color::DarkCyan)
                        | Some(Color::Grey)
                ),
            "{name} sets an unsafe foreground color: {:?}",
            style.fg
        );
        assert!(style.bg.is_none(), "{name} sets a background color");
    }
}

/// Ensures the personalized `tau-dpc` theme explicitly renders submitted user
/// prompts bright white at normal weight, keeping Markdown strong
/// distinguishable.
#[test]
fn builtin_dpc_theme_resolves_submitted_user_prompts_as_bright_white() {
    let theme = Theme::builtin_dpc();
    let prompt = theme.resolve_style(&StyleName::new("user.prompt"));

    assert!(!prompt.bold);
    assert_eq!(prompt.fg, Some(Color::White));
    assert!(prompt.bg.is_none());
}

/// Ensures queued user prompts retain bright white text at normal weight.
#[test]
fn builtin_dpc_theme_keeps_queued_user_prompts_normal_weight() {
    let theme = Theme::builtin_dpc();
    let prompt = theme.resolve_style(&StyleName::new("user.prompt.queued"));

    assert!(!prompt.bold);
    assert_eq!(prompt.fg, Some(Color::White));
    assert!(prompt.bg.is_none());
}

/// Only the personalized built-in paints the live input element with terminal
/// palette zero, not RGB black; transcript prompts retain their backgrounds.
#[test]
fn builtin_input_background_is_scoped_to_dpc_composer() {
    for name in BUILTIN_THEME_NAMES {
        let theme = Theme::builtin_named(name).expect("registered built-in theme");
        let background = theme
            .resolve_style(&StyleName::new(crate::names::PROMPT_INPUT))
            .bg;
        assert_eq!(background, (*name == "tau-dpc").then_some(Color::Black));
        let selection = StyleName::new(crate::names::PROMPT_SELECTION);
        if *name == "tau-dpc" {
            let style = theme.resolve_style(&selection);
            assert_eq!(style.fg, Some(Color::Black));
            assert!(style.bg.is_some());
            assert!(!style.bold && !style.underline);
        } else {
            assert!(!theme.has_style(&selection));
        }
        for style in ["user.prompt", "user.prompt.queued", "prompt.cwd"] {
            assert!(theme.resolve_style(&StyleName::new(style)).bg.is_none());
        }
    }
}

/// Ensures user-authored top-level and style-field typos are rejected instead
/// of being silently ignored and producing confusing styling behavior.
#[test]
fn theme_rejects_unknown_fields() {
    for input in [
        r#"{ unexpected: true }"#,
        r#"{ styles: { prompt: { foreground: "green" } } }"#,
    ] {
        let error = Theme::parse(input).expect_err("unknown field should fail");
        assert!(error.to_string().contains("unknown field"), "got: {error}");
    }
}

/// Ensures every built-in emphasizes under-quota status and distinguishes
/// dangerous quota status from over-limit and unknown status.
#[test]
fn builtins_emphasize_under_quota_and_distinguish_danger() {
    for name in BUILTIN_THEME_NAMES {
        let theme = Theme::builtin_named(name).expect("registered built-in theme");
        let under = theme.resolve_style(&StyleName::new(crate::names::STATUS_QUOTA_UNDER));
        let aligned = theme.resolve_style(&StyleName::new(crate::names::STATUS_QUOTA_ALIGNED));
        let over = theme.resolve_style(&StyleName::new(crate::names::STATUS_QUOTA_OVER));
        let danger = theme.resolve_style(&StyleName::new(crate::names::STATUS_QUOTA_DANGER));
        let unknown = theme.resolve_style(&StyleName::new(crate::names::STATUS_QUOTA_UNKNOWN));
        assert!(under.bold);
        assert!(under.fg.is_some());
        assert!(matches!(under.fg, Some(Color::Green | Color::DarkGreen)));
        assert!(matches!(aligned.fg, Some(Color::Blue | Color::DarkBlue)));
        assert!(matches!(over.fg, Some(Color::Yellow | Color::DarkYellow)));
        assert!(matches!(danger.fg, Some(Color::Red | Color::DarkRed)));
        assert_ne!(over.fg, danger.fg);
        assert_ne!(unknown.fg, danger.fg);
    }
}
