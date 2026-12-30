use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::process::Command;
use std::rc::Rc;
use std::sync as path_std_sync;
use std::sync::atomic as path_std_sync_atomic;
use std::time::{Duration, Instant};

use tau_cli_term_raw::Term;
use tau_config::settings as path_tau_config_settings;

use super::finished_response_projection::assistant_text_with_citations;
use super::selection_intent::{InitialAttachTarget, SelectionIntent};
use super::{
    AgentActivity, EventRenderer, MessageRenderMode, QUEUED_PROJECTION_WINDOW_BYTES,
    assistant_text_from_message_item, assistant_text_from_output_items, bounded_queued_line_end,
    bounded_queued_line_start, content_part_text, presentation_fact_name, queued_prompt_projection,
    reasoning_text_from_output_items,
};
use crate::chat::{DraftSlot, queue_prompt_draft_snapshot};
use crate::renderer_handle::RendererHandle;
use crate::tool_render::{ToolStatus, render_tool_use_state};
use crate::ui_prompt::CreateUserAgentPromptOptions;

/// Live OSC events must reach the terminal in the right form even when an
/// isolated pane removes the tmux control socket from the environment.
#[test]
fn osc_notification_follows_tmux_environment() {
    const CHILD: &str = "TAU_TEST_OSC_NOTIFICATION_CHILD";
    const TEST: &str = "event_renderer::tests::osc_notification_follows_tmux_environment";
    const PLAIN: &str = "\x1b]1337;SetUserVar=tau-osc-test=aGVsbG8=\x07";
    const WRAPPED: &str = "\x1bPtmux;\x1b\x1b]1337;SetUserVar=tau-osc-test=aGVsbG8=\x07\x1b\\";

    if std::env::var_os(CHILD).is_some() {
        let (_term, handle, _input) = Term::new_virtual(
            80,
            24,
            "> ",
            Box::new(std::io::stdout()),
            tau_cli_term::CursorShape::Bar,
        );
        let mut renderer = EventRenderer::new(
            handle.clone(),
            tau_cli_term::CompletionData::new(),
            tau_themes::Theme::new(),
        );
        renderer.handle(&tau_proto::Event::Osc1337SetUserVar(
            tau_proto::Osc1337SetUserVar {
                name: "tau-osc-test".into(),
                value: "hello".into(),
            },
        ));
        handle.redraw_sync();
        return;
    }

    let exe = std::env::current_exe().expect("current test executable");
    for (tmux, program, term, expected) in [
        (None, Some("tmux"), "xterm-256color", WRAPPED),
        (Some("/unused/tmux,1,0"), None, "screen-256color", WRAPPED),
        (None, Some("WezTerm"), "xterm-256color", PLAIN),
        (None, Some("tmux-other"), "tmux-256color", PLAIN),
        (None, None, "screen-256color", PLAIN),
    ] {
        let mut child = Command::new(&exe);
        child
            .args(["--exact", TEST, "--nocapture"])
            .env(CHILD, "1")
            .env_remove("TMUX")
            .env_remove("TERM_PROGRAM")
            .env("TERM", term);
        if let Some(tmux) = tmux {
            child.env("TMUX", tmux);
        }
        if let Some(program) = program {
            child.env("TERM_PROGRAM", program);
        }
        let output = child.output().expect("run isolated OSC notification test");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{stdout}\n{:?}", output.stderr);
        assert!(
            stdout.contains(expected)
                && stdout.matches("SetUserVar=tau-osc-test=").count() == 1
                && (expected == WRAPPED || !stdout.contains("\x1bPtmux;")),
            "TMUX={tmux:?} TERM_PROGRAM={program:?} TERM={term}: {stdout:?}"
        );
    }
}

#[test]
fn response_trailer_waits_for_authoritative_terminal() {
    let mut renderer = renderer_for_agent_id_tests();
    let mut append = |output_index, phase, chunk: &str| {
        let update = tau_proto::ProviderResponseUpdated {
            agent_prompt_id: tau_proto::AgentPromptId::parse("sp-trailer")
                .expect("valid prompt id"),
            agent_id: agent_id("main"),
            deltas: vec![tau_proto::ProviderResponseTextDelta::Message {
                output_index,
                text: chunk.to_owned(),
                phase,
            }],
            compaction: None,
            status: None,
            response_stats: None,
            originator: tau_proto::PromptOriginator::User,
        };
        renderer.accumulate_response_update(&update).0
    };
    assert_eq!(
        append(0, Some(tau_proto::MessagePhase::Commentary), "Answer.\nt"),
        "Answer.\n"
    );
    for piece in ["au-", "status: ", "done - Tested", "\n\n"] {
        assert_eq!(
            append(0, Some(tau_proto::MessagePhase::Commentary), piece),
            "Answer.\n"
        );
    }
    assert_eq!(
        append(
            2,
            Some(tau_proto::MessagePhase::PartialAnswer),
            "Next.\ntau-request-attention: Pick one.\ntau-status: done - Finished"
        ),
        "Answer.\nNext.\n"
    );
    assert_eq!(
        append(0, Some(tau_proto::MessagePhase::Commentary), "More prose"),
        "Answer.\ntau-status: done - Tested\n\nMore proseNext.\n"
    );
}

/// Other agent and session views get the source identity but not the question.
#[test]
fn request_attention_shows_only_source_in_other_views() {
    use tau_harness::ui_alert::{UiAlert, UiAlertKind};
    let (_term, handle, vt) = crate::tests::setup(80, 24);
    let mut renderer = EventRenderer::new(
        handle.clone(),
        tau_cli_term::CompletionData::new(),
        tau_themes::Theme::new(),
    );
    // Input may target the requester before its transcript replaces the visible
    // one.
    renderer.selection.current_agent_id = Some(agent_id("worker"));
    renderer.selection.displayed_agent_id = Some(agent_id("main"));
    let request = tau_proto::Event::AgentAttentionRequested(tau_proto::AgentAttentionRequested {
        session_id: "session".parse().expect("valid session id"),
        agent_id: agent_id("worker"),
        reason: "Pick the target.".into(),
    });
    renderer.handle_replay_socket_delivery(
        &request,
        tau_proto::UnixMicros::new(1),
        RendererDeliveryId::new(1),
    );
    handle.redraw_sync();
    assert!(!vt.screen_contains(80, "requests your attention"));

    renderer.handle(&request);
    let local = "session".parse().expect("local session");
    let attention = |session| UiAlert {
        session,
        agent: agent_id("worker"),
        kind: UiAlertKind::Attention,
    };
    renderer.show_live_ui_alert(&local, attention(local.clone()));
    renderer.show_live_ui_alert(&local, attention("other".parse().expect("foreign session")));
    renderer.show_live_ui_alert(
        &local,
        UiAlert {
            session: "tau-zulip-bot".parse().expect("foreign session"),
            agent: agent_id("zulip-bot-OLAZ"),
            kind: UiAlertKind::CacheMiss {
                prompt: "ap-zulip-bot-OLAZ-7937".parse().expect("cache prompt"),
                reusable: 82944,
                cached: 3968,
            },
        },
    );
    handle.redraw_sync();
    let output = vt.screen_text(80).join("\n");
    for session in ["session", "other"] {
        let notice = format!("□ {session}/worker requests your attention");
        assert_eq!(
            output
                .lines()
                .filter(|line| line.trim_end() == notice)
                .count(),
            1,
            "{output}"
        );
    }
    assert!(!output.contains("Pick the target."), "{output}");
    assert!(
        output.lines().any(|line| line.trim_end()
            == "□ severe cache miss: cache-miss:tau-zulip-bot:ap-zulip-bot-OLAZ-7937"),
        "{output}"
    );
}

#[test]
fn live_retirement_clears_only_the_local_runtime_attention_row() {
    use tau_harness::ui_alert::{UiAlert, UiAlertKind};
    use tau_proto::{AgentAttentionRequested, Event, SessionId};

    let (_term, handle, vt) = crate::tests::setup(80, 24);
    let mut renderer = EventRenderer::new(
        handle.clone(),
        tau_cli_term::CompletionData::new(),
        tau_themes::Theme::builtin(),
    );
    let local: SessionId = "local".parse().expect("session");
    let other: SessionId = "other".parse().expect("session");
    let worker = agent_id("worker");
    renderer.session.current_session_id = Some(local.clone());
    renderer.switch_agent(worker.clone());
    let ask = |id| {
        Event::AgentAttentionRequested(AgentAttentionRequested {
            session_id: local.clone(),
            agent_id: id,
            reason: "Pick a target.".into(),
        })
    };
    renderer.handle(&ask(worker.clone()));
    renderer.handle(&ask(agent_id("peer")));
    renderer.show_live_ui_alert(
        &local,
        UiAlert {
            session: other.clone(),
            agent: worker.clone(),
            kind: UiAlertKind::Attention,
        },
    );
    let check = |active| {
        handle.redraw_sync();
        assert!(vt.screen_contains(80, "Pick a target."));
        assert!(vt.screen_contains(80, "other/worker requests your attention"));
        assert!(vt.screen_contains(80, "local/peer requests your attention"));
        assert_eq!(
            vt.screen_contains(80, "local/worker requests your attention"),
            active
        );
    };
    let unload = |session_id| {
        Event::SessionAgentUnloaded(tau_proto::SessionAgentUnloaded {
            session_id,
            agent_id: worker.clone(),
        })
    };
    let unavailable = Event::AgentRuntimeUnavailable(tau_proto::AgentRuntimeUnavailable {
        session_id: local.clone(),
        agent_id: worker.clone(),
    });
    renderer.handle(&unload(other));
    for (n, event) in [(1, unload(local.clone())), (2, unavailable.clone())] {
        renderer.handle_replay_socket_delivery(
            &event,
            tau_proto::UnixMicros::new(n),
            RendererDeliveryId::new(n),
        );
        check(true);
    }
    renderer.handle(&unload(local.clone()));
    check(false);
    renderer.handle(&Event::AgentStarted(tau_proto::AgentStarted {
        creator: Some(tau_proto::AgentCreator::default()),
        agent_id: worker.clone(),
        parent_agent: None,
        role: "reviewer".into(),
        display_name: None,
        metadata: Vec::new(),
        ephemeral: false,
    }));
    check(false);
    renderer.handle(&ask(worker.clone()));
    check(true);
    renderer.handle(&unavailable);
    check(false);
}

/// Attention belongs to the attachment, not a turn or transcript snapshot.
#[test]
fn attention_survives_switches_and_renews_only_the_foreign_deadline() {
    use std::time::{Duration, Instant};

    use tau_harness::ui_alert::{UiAlert, UiAlertKind};
    use tau_proto::{AgentAttentionRequested, AgentUserInteractionRecorded, Event, SessionId};

    let (_term, handle, vt) = crate::tests::setup(80, 24);
    let mut renderer = EventRenderer::new(
        handle.clone(),
        tau_cli_term::CompletionData::new(),
        tau_themes::Theme::new(),
    );
    let local: SessionId = "local".parse().expect("session");
    renderer.session.current_session_id = Some(local.clone());
    let worker = agent_id("worker");
    let ask = Event::AgentAttentionRequested(AgentAttentionRequested {
        session_id: local.clone(),
        agent_id: worker.clone(),
        reason: "Private".into(),
    });
    let reply = Event::AgentUserInteractionRecorded(AgentUserInteractionRecorded {
        agent_id: worker.clone(),
    });
    let alert = |session: &str, kind| UiAlert {
        session: session.parse().expect("session"),
        agent: worker.clone(),
        kind,
    };
    let check = |expected: &[&str]| {
        handle.redraw_sync();
        let mut rows = vt
            .screen_text(80)
            .into_iter()
            .filter(|line| line.contains("requests your attention"))
            .map(|line| line.trim_end().to_owned())
            .collect::<Vec<_>>();
        rows.sort();
        assert_eq!(
            rows,
            expected
                .iter()
                .map(|id| format!("□ {id}/worker requests your attention"))
                .collect::<Vec<_>>()
        );
    };
    let start = Instant::now();
    let later = |secs| start + Duration::from_secs(secs);
    renderer.handle(&ask);
    renderer.handle(&ask);
    renderer.show_live_ui_alert_at(&local, alert("other", UiAlertKind::Attention), start);
    renderer.switch_agent(worker.clone());
    renderer.switch_agent(agent_id("main"));
    renderer.clear_selected_agent();
    renderer.apply_theme(crate::tests::cli_test_theme());
    renderer.show_live_ui_alert(&local, alert("local", UiAlertKind::AttentionCleared));
    renderer.handle_replay_socket_delivery(
        &reply,
        tau_proto::UnixMicros::new(1),
        RendererDeliveryId::new(1),
    );
    renderer.show_live_ui_alert_at(&local, alert("other", UiAlertKind::Attention), later(60));
    renderer.expire_attention(later(3659));
    check(&["local", "other"]);
    renderer.expire_attention(later(3660));
    check(&["local"]);
    renderer.show_live_ui_alert(&local, alert("other", UiAlertKind::Attention));
    renderer.handle(&reply);
    renderer.switch_agent(worker.clone());
    check(&["other"]);
    renderer.show_live_ui_alert(&local, alert("other", UiAlertKind::AttentionCleared));
    renderer.switch_agent(agent_id("main"));
    check(&[]);
    renderer.handle(&ask);
    renderer.handle(&Event::AgentPromptSubmitted(
        tau_proto::AgentPromptSubmitted {
            internal_content: None,
            delayed: true,
            inference_activation: false,
            agent_id: worker,
            text: "previously accepted".to_owned(),
            trusted_internal_spans: Vec::new(),
            message_class: tau_proto::PromptMessageClass::User,
            internal_kind: None,
            originator: tau_proto::PromptOriginator::User,
            submission_source: tau_proto::PromptSubmissionSource::HumanUi,
            display_name: None,
            ctx_id: None,
        },
    ));
    check(&["local"]);
}

/// Only a live delivery in the requesting transcript shows the question.
#[test]
fn request_attention_shows_warning_response_in_own_view() {
    use tau_harness::ui_alert::{UiAlert, UiAlertKind};
    let (_term, handle, vt) = crate::tests::setup(80, 24);
    let mut renderer = EventRenderer::new(
        handle.clone(),
        tau_cli_term::CompletionData::new(),
        tau_themes::Theme::builtin(),
    );
    let session: tau_proto::SessionId = "nix-abcd".parse().expect("valid session id");
    let worker = agent_id("coordinator-Sg5t");
    renderer.switch_agent(worker.clone());
    let request = tau_proto::Event::AgentAttentionRequested(tau_proto::AgentAttentionRequested {
        session_id: session.clone(),
        agent_id: worker.clone(),
        reason: "Pick the target.".into(),
    });
    renderer.handle_replay_socket_delivery(
        &request,
        tau_proto::UnixMicros::new(1),
        RendererDeliveryId::new(1),
    );
    renderer.handle_cold_attach_replay_socket_delivery(
        &request,
        tau_proto::UnixMicros::new(1),
        RendererDeliveryId::new(2),
    );
    renderer.set_cold_attach_redraw(None);
    renderer.handle(&request);
    renderer.show_live_ui_alert(
        &session,
        UiAlert {
            session: session.clone(),
            agent: worker,
            kind: UiAlertKind::Attention,
        },
    );
    handle.redraw_sync();
    let rows = vt.screen_text(80);
    let mut matches = rows
        .iter()
        .enumerate()
        .filter(|(_, line)| line.contains("Pick the target."));
    let (row, line) = matches.next().expect("the question is visible");
    assert_eq!(line.trim_end(), "◆ Pick the target.");
    assert_eq!(matches.next(), None, "{rows:?}");
    assert!(vt.screen_contains(80, "requests your attention"));
    let expected = if std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty()) {
        vt100::Color::Default
    } else {
        vt100::Color::Idx(9)
    };
    assert_eq!(vt.cell_style(row as u16, 2).0, expected);

    renderer.switch_agent(agent_id("main"));
    handle.redraw_sync();
    assert!(!vt.screen_contains(80, "Pick the target."));
}

/// Task presentation removes only typed spans, including overlapping bootstrap
/// ranges, and fails closed on corrupt UTF-8 offsets rather than leaking them.
#[test]
fn delegated_task_payload_respects_authenticated_ranges() {
    use super::prompt_projection::custom_task_text;

    let span = |start, end| tau_proto::TrustedInternalSpan {
        authority: tau_proto::ContextAuthority::System,
        envelope: Some(tau_proto::SemanticEnvelope::AgentContext),
        start,
        end,
    };
    assert_eq!(
        custom_task_text("🧪 literal <agent_context>", &[]),
        "🧪 literal <agent_context>"
    );
    assert_eq!(
        custom_task_text("hidden task", &[span(3, 7), span(0, 5)]),
        "task"
    );
    for ranges in [vec![span(1, 4)], vec![span(4, 1)], vec![span(0, 99)]] {
        assert_eq!(custom_task_text("🧪 task", &ranges), "");
    }
}

fn agent_id(value: &str) -> tau_proto::AgentId {
    tau_proto::AgentId::parse(value).expect("valid test agent id")
}

/// Quota backgrounds must cover blank capacity without leaking into neighboring
/// status items; a status foreground remains independently themeable.
#[test]
fn quota_widget_styles_both_cells_and_drops_atomically() {
    use tau_cli_term::{Color, PriorityLine, PriorityLineAlignment, PriorityLinePriority};
    use tau_themes::{Theme, names};

    let theme = Theme::parse(
        r##"{styles: {
            "status.quota": {bg: "#123456"},
            "status.quota.aligned": {fg: "cyan"}
        }}"##,
    )
    .expect("custom quota theme");
    for glyph in ["▏ ", "█ ", "█▏", "██", "▁▁", "?"] {
        let chip = super::quota_status_chip(&theme, names::STATUS_QUOTA_ALIGNED, glyph);
        let mut line = PriorityLine::new();
        line.push(
            PriorityLinePriority::new(0),
            PriorityLineAlignment::Left,
            "A",
        );
        line.push(
            PriorityLinePriority::new(50),
            PriorityLineAlignment::Right,
            chip,
        );
        let width = unicode_width::UnicodeWidthStr::width(glyph) + 2;
        let cells = line.layout(width);
        assert_eq!(
            cells.iter().map(|cell| cell.ch).collect::<String>(),
            format!("A {glyph}")
        );
        assert_eq!(cells[0].style.bg, None);
        assert_eq!(cells[1].style.bg, None);
        for cell in &cells[2..] {
            assert_eq!(
                cell.style.bg,
                Some(Color::Rgb {
                    r: 0x12,
                    g: 0x34,
                    b: 0x56
                })
            );
            assert_eq!(cell.style.fg, Some(Color::Cyan));
        }
        let narrow = line.layout(width - 1);
        assert!(narrow.iter().all(|cell| cell.style.bg.is_none()));
        assert_eq!(narrow[0].ch, 'A');
    }
}

/// Partial-answer text stays renderable as ordinary answer text while editor
/// final-answer summaries omit it, including after durable decoding.
#[test]
fn partial_answer_is_visible_but_not_a_final_summary() {
    let message = tau_proto::MessageItem {
        provider_content: Vec::new(),
        role: tau_proto::ContextRole::Assistant,
        content: vec![tau_proto::ContentPart::Text {
            text: "Stable fragment".to_owned(),
        }],
        phase: Some(tau_proto::MessagePhase::PartialAnswer),
        responses_raw_json: None,
    };
    let cold: tau_proto::MessageItem =
        serde_json::from_value(serde_json::to_value(&message).expect("encode")).expect("decode");
    assert_eq!(
        assistant_text_from_message_item(&cold, &mut 0).as_deref(),
        Some("Stable fragment")
    );
    assert!(
        assistant_text_from_output_items(&[tau_proto::ContextItem::Message(cold)], &mut 0)
            .is_none()
    );
}

/// Finished live and replayed messages use typed citation metadata for links
/// and retain the fixed visible diagnostic for malformed provider annotations.
#[test]
fn typed_url_citations_project_links_and_invalid_diagnostic() {
    let message = tau_proto::MessageItem {
        provider_content: Vec::new(),
        role: tau_proto::ContextRole::Assistant,
        content: vec![
            tau_proto::ContentPart::Text {
                text: "α source".to_owned(),
            },
            tau_proto::ContentPart::UrlCitation {
                citation: tau_proto::UrlCitation::try_new(
                    2,
                    8,
                    "https://example.com/a)b",
                    "\"] hostile",
                )
                .expect("valid citation"),
            },
            tau_proto::ContentPart::UrlCitation {
                citation: tau_proto::UrlCitation::try_new(
                    3,
                    7,
                    "https://overlap.example/",
                    "overlap",
                )
                .expect("valid citation"),
            },
            tau_proto::ContentPart::CitationMetadataInvalid,
        ],
        phase: None,
        responses_raw_json: Some("provider replay only".to_owned()),
    };
    let mut allocations = 0;
    let projected = assistant_text_with_citations(&message, &[], &mut allocations)
        .expect("assistant projection");
    assert_eq!(
        projected,
        "α source\n\nSources:\n- [\"\\] hostile](<https://example.com/a)b>)\n- [overlap](<https://overlap.example/>)\n\ncitation metadata invalid"
    );
}

/// Settling a streamed link that the provider also annotated keeps its visible
/// label and URL instead of displaying its Markdown syntax inside a new link.
#[test]
fn settled_citations_keep_existing_markdown_links() {
    let text = "α result ([Docs](https://example.test/docs)). [Guide](<https://example.test/a)b>) and notes. [Old](https://example.test/old).\n\n`【0†source】 citeturn1view2`";
    let mut content = vec![tau_proto::ContentPart::Text {
        text: text.to_owned(),
    }];
    for (span, url) in [
        (
            "([Docs](https://example.test/docs))",
            "https://example.test/docs",
        ),
        (
            "[Guide](<https://example.test/a)b>)",
            "https://example.test/a)b",
        ),
        ("notes", "https://example.test/notes"),
        (
            "[Old](https://example.test/old)",
            "https://example.test/new",
        ),
    ] {
        let (prefix, _) = text.split_once(span).expect("citation span");
        let start = u32::try_from(prefix.chars().count()).expect("bounded test prefix");
        let end = start + u32::try_from(span.chars().count()).expect("bounded test span");
        content.push(tau_proto::ContentPart::UrlCitation {
            citation: tau_proto::UrlCitation::try_new(start, end, url, "").expect("valid citation"),
        });
    }
    let message = tau_proto::MessageItem {
        provider_content: Vec::new(),
        role: tau_proto::ContextRole::Assistant,
        content,
        phase: None,
        responses_raw_json: None,
    };
    let projected = assistant_text_with_citations(&message, &[], &mut 0).expect("projection");
    let block = crate::markdown_render::markdown_block_with_osc8(
        &crate::tests::cli_test_theme(),
        tau_themes::names::AGENT_RESPONSE,
        &projected,
        true,
    );
    let visible = block_text(&block);
    assert!(visible.starts_with("α result (Docs). Guide and notes. "));
    assert!(visible.ends_with("\n\n`【0†source】 citeturn1view2`"));
    let links = block
        .content
        .spans()
        .iter()
        .filter_map(|span| {
            span.hyperlink
                .as_deref()
                .map(|target| (span.text.as_str(), target))
        })
        .collect::<Vec<_>>();
    assert_eq!(links.len(), 4);
    assert_eq!(
        links[..3],
        [
            ("Docs", "https://example.test/docs"),
            ("Guide", "https://example.test/a)b"),
            ("notes", "https://example.test/notes"),
        ]
    );
    assert_eq!(links[3].1, "https://example.test/new");
}

/// Rendering uses the canonical URL owned by the validated citation and never
/// rewrites a backslash into a different authority.
#[test]
fn citation_projection_preserves_canonical_url_authority() {
    let citation = tau_proto::UrlCitation::try_new(
        0,
        4,
        r"https://good.example\@evil.example/path",
        "hostile ) ] \" title",
    )
    .expect("URL parser canonicalizes the provider spelling");
    let canonical = citation.url().to_owned();
    let message = tau_proto::MessageItem {
        provider_content: Vec::new(),
        role: tau_proto::ContextRole::Assistant,
        content: vec![
            tau_proto::ContentPart::Text {
                text: "link".to_owned(),
            },
            tau_proto::ContentPart::UrlCitation { citation },
        ],
        phase: None,
        responses_raw_json: None,
    };
    let mut allocations = 0;
    let projected =
        assistant_text_with_citations(&message, &[], &mut allocations).expect("projection");
    let destination = projected
        .strip_prefix("[link](")
        .and_then(|value| value.strip_suffix(')'))
        .expect("single Markdown destination");
    assert_eq!(
        destination
            .strip_prefix('<')
            .and_then(|value| value.strip_suffix('>')),
        Some(canonical.as_str())
    );
    assert!(tau_proto::UrlCitation::try_new(0, 1, "https://example.com/a b", "space").is_err());
}

pub(super) fn renderer_for_agent_id_tests() -> super::EventRenderer {
    let (_term, handle, _input) = Term::new_virtual(
        80,
        24,
        "> ",
        Box::new(std::io::sink()),
        tau_cli_term::CursorShape::Bar,
    );
    super::EventRenderer::new(
        handle,
        tau_cli_term::CompletionData::new(),
        crate::tests::cli_test_theme(),
    )
}

/// Counts visible output blocks without changing the renderer's owned snapshot.
fn visible_block_count(renderer: &mut super::EventRenderer) -> usize {
    let snapshot = renderer.resources.handle.take_output_snapshot();
    let count = snapshot.block_count();
    renderer.resources.handle.replace_output_snapshot(snapshot);
    count
}

#[test]
fn detached_snapshot_round_trip_preserves_visible_output() {
    let (_term, terminal, vt) = crate::tests::setup(100, 24);
    let mut handle = RendererHandle::new(terminal.clone());
    handle.print_output("visible", tau_cli_term::StyledBlock::new("visible row"));
    let mut detached = tau_cli_term::OutputSnapshot::default();
    detached.print_output("hidden", tau_cli_term::StyledBlock::new("hidden row"));
    handle.select_detached(detached);

    let mut snapshot = handle.take_output_snapshot();
    assert_eq!(snapshot.block_count(), 1);
    snapshot.print_output(
        "new-hidden",
        tau_cli_term::StyledBlock::new("new hidden row"),
    );
    handle.replace_output_snapshot(snapshot);
    assert_eq!(handle.take_detached().block_count(), 2);

    terminal.redraw_sync();
    assert!(vt.screen_contains(100, "visible row"));
    assert!(!vt.screen_contains(100, "hidden row"));
}

#[test]
fn detached_prompt_terminal_does_not_rebuild_selected_status() {
    let (_term, handle, vt) = crate::tests::setup(100, 24);
    let mut renderer = crate::tests::marker_test_renderer(handle.clone());
    let worker = agent_id("worker");
    let prompt = tau_proto::AgentPromptId::parse("ap-detached-status").expect("prompt id");
    renderer.handle(&tau_proto::Event::AgentPromptStarted(
        tau_proto::AgentPromptStarted {
            compaction_recall_blob: None,
            agent_prompt_id: prompt.clone(),
            agent_id: worker.clone(),
            session_id: tau_proto::SessionId::parse("s1").expect("session id"),
            model: "test/model".parse().expect("model"),
            model_params: Some(tau_proto::ModelParams::default()),
            outer_turn_id: None,
            operation: tau_proto::PromptOperation::Inference,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: None,
        },
    ));
    renderer.switch_agent(worker.clone());
    assert!(renderer.main_agent_turn_active_for_test());
    handle.redraw_sync();
    assert!(vt.screen_contains(100, "✨ @worker"));
    renderer.switch_agent(agent_id("main"));
    handle.redraw_sync();
    let redraws = renderer.redraw_request_count_for_test();
    let replacements = renderer.block_replacement_count_for_test();

    // Isolate the detached fold: global cancellation metadata can refresh
    // the visible side-agent count before routing the terminal.
    let terminal = tau_proto::Event::AgentPromptTerminated(tau_proto::AgentPromptTerminated {
        agent_id: worker.clone(),
        agent_prompt_id: prompt,
        reason: tau_proto::AgentPromptTerminationReason::Canceled,
        originator: tau_proto::PromptOriginator::User,
        automatic_compaction_decision: None,
    });
    renderer.handle_recorded_at_for_hidden_agent(
        &super::PreparedRendererEvent::new(&terminal),
        tau_proto::UnixMicros::new(1),
        worker,
    );
    assert_eq!(renderer.redraw_request_count_for_test(), redraws);
    assert_eq!(renderer.block_replacement_count_for_test(), replacements);
}

/// Status changes render once in their owner's transcript. Catch-up and
/// unrelated stats refreshes only update current state.
#[test]
fn work_status_changes_render_in_the_reporting_agents_transcript() {
    use tau_proto::AgentWorkStatusPhase::{Blocked, Done, Unknown, Waiting, Working};

    let (_term, handle, vt) = crate::tests::setup(48, 24);
    let mut renderer = EventRenderer::new(
        handle.clone(),
        tau_cli_term::CompletionData::new(),
        tau_themes::Theme::new(),
    );
    let session: tau_proto::SessionId = "session-1".parse().expect("valid session id");
    let main = agent_id("main");
    let worker = agent_id("worker");
    renderer.session.current_session_id = Some(session.clone());
    renderer.selection.current_agent_id = Some(main.clone());
    renderer.selection.displayed_agent_id = Some(main.clone());
    let stats = |agent: &tau_proto::AgentId, phase, title: &str, runtime_state| {
        tau_proto::Event::AgentStatsUpdated(tau_proto::AgentStatsUpdated {
            session_id: session.clone(),
            agent_id: agent.clone(),
            work_status: tau_proto::WorkStatusSnapshot::new(phase, Some(title.to_owned()))
                .expect("canonical status"),
            navigation_mode: tau_proto::AgentNavigationMode::ActiveAuto,
            runtime_state,
            turn_activity: tau_proto::AgentTurnActivity::Idle,
            tools: Default::default(),
            context: Default::default(),
            inner_turns_total: None,
            queued_context_items: None,
            estimated_api_cost: Default::default(),
            creator_subtree_estimated_api_cost: Default::default(),
        })
    };
    let idle = tau_proto::AgentRuntimeState::Idle;
    let running = tau_proto::AgentRuntimeState::Running;
    let baseline = stats(&main, Working, "previous work", running);
    renderer.handle_replay_socket_delivery(
        &baseline,
        tau_proto::UnixMicros::new(1),
        RendererDeliveryId::new(1),
    );
    renderer.handle(&baseline);
    renderer.handle_cold_attach_socket_delivery(
        &stats(&worker, Working, "previous worker task", running),
        tau_proto::UnixMicros::new(2),
        RendererDeliveryId::new(2),
        true,
    );
    renderer.handle_cold_attach_socket_delivery(
        &stats(&worker, Blocked, "Need access", idle),
        tau_proto::UnixMicros::new(3),
        RendererDeliveryId::new(3),
        false,
    );
    renderer.set_cold_attach_redraw(None);
    let title = "Build the new output and exercise narrow transcript wrapping to the very end";
    renderer.handle(&stats(&main, Working, title, running));
    renderer.handle(&stats(&main, Working, title, idle));
    renderer.handle(&stats(&main, Unknown, title, idle));
    renderer.handle(&stats(&main, Waiting, "Wait for \u{202e}build", idle));
    renderer.handle(&stats(&main, Done, "Build complete", idle));
    handle.redraw_sync();
    let output = vt.screen_text(48).join("\n");
    assert_eq!(output.matches("status working -").count(), 1, "{output}");
    assert!(output.contains("to the very end"), "{output}");
    assert!(
        output.contains("status waiting - Wait for \\u{202E}build"),
        "{output}"
    );
    assert!(output.contains("status done - Build complete"), "{output}");
    for unexpected in ["previous work", "status unknown", "Need access", "\u{202e}"] {
        assert!(!output.contains(unexpected), "{output}");
    }

    renderer.show_agent_transcript(worker);
    handle.redraw_sync();
    let output = vt.screen_text(48).join("\n");
    assert!(output.contains("status blocked - Need access"), "{output}");
    assert!(!output.contains("previous worker task"), "{output}");
    assert!(!output.contains("Build complete"), "{output}");
}

/// Unhandled durable observations and metadata mutations must remain harmless
/// even if delivered during cold attach or later-agent replay. The UI does not
/// need a harness-side event filter to protect its current pending state.
#[test]
fn irrelevant_replay_facts_preserve_current_ui_state() {
    for cold_attach in [false, true] {
        let mut renderer = renderer_for_agent_id_tests();
        let agent = agent_id("main");
        renderer.selection.current_agent_id = Some(agent.clone());
        renderer.selection.displayed_agent_id = Some(agent.clone());
        renderer.handle_agent_prompt_queued(&tau_proto::AgentPromptQueued {
            agent_id: agent.clone(),
            text: "still pending".to_owned(),
            message_class: tau_proto::PromptMessageClass::User,
            retain_on_user_cancel: false,
        });
        renderer
            .resources
            .handle
            .force_selected_delivery_tracking_for_test();
        let events = [
            tau_proto::Event::AgentMetadataSet(tau_proto::AgentMetadataSet {
                agent_id: agent.clone(),
                key: tau_proto::AgentMetadataKey::new("ext_test_old"),
                value: tau_proto::CborValue::Text("obsolete metadata".to_owned()),
                mutation_id: None,
                inheritable: false,
            }),
            tau_proto::Event::AgentToolDispatchObserved(tau_proto::AgentToolDispatchObserved {
                call: tau_proto::ToolCallRef {
                    declaration: tau_proto::ObservationId::from_bytes([1; 16]),
                    item_index: 0,
                },
            }),
        ];
        for (index, event) in events.iter().enumerate() {
            let delivery_id = RendererDeliveryId::new(index as u64 + 1);
            if cold_attach {
                renderer.handle_cold_attach_replay_socket_delivery(
                    event,
                    tau_proto::UnixMicros::new(1),
                    delivery_id,
                );
            } else {
                renderer.handle_replay_socket_delivery(
                    event,
                    tau_proto::UnixMicros::new(1),
                    delivery_id,
                );
            }
            assert!(!renderer.resources.handle.selected_delivery_mutated());
        }
        assert_eq!(renderer.selection.current_agent_id, Some(agent.clone()));
        assert_eq!(renderer.selection.displayed_agent_id, Some(agent));
        assert_eq!(renderer.transcript.runtime.queued_user_blocks.len(), 1);
        assert_eq!(
            renderer.transcript.runtime.queued_user_blocks[0].text,
            "still pending"
        );
        assert!(renderer.event_owners.prompt_agents.is_empty());
        assert!(renderer.event_owners.tool_agents.is_empty());
    }
}

/// User cancellation keeps only the slot that the harness marked for retention,
/// even when another hidden slot has identical text and message class.
#[test]
fn user_cancel_reconciliation_preserves_only_reserved_queued_continuation() {
    let mut renderer = renderer_for_agent_id_tests();
    let agent = agent_id("main");
    let active_prompt_id = tau_proto::AgentPromptId::parse("active").expect("valid prompt id");
    renderer.selection.current_agent_id = Some(agent.clone());
    renderer.selection.displayed_agent_id = Some(agent.clone());
    for (text, message_class, retain_on_user_cancel) in [
        (
            "ordinary before",
            tau_proto::PromptMessageClass::User,
            false,
        ),
        (
            tau_proto::OUTPUT_LENGTH_CONTINUATION_INSTRUCTION,
            tau_proto::PromptMessageClass::Internal,
            false,
        ),
        (
            tau_proto::OUTPUT_LENGTH_CONTINUATION_INSTRUCTION,
            tau_proto::PromptMessageClass::Internal,
            true,
        ),
        ("timer", tau_proto::PromptMessageClass::Internal, false),
        ("ordinary after", tau_proto::PromptMessageClass::User, false),
    ] {
        renderer.handle_agent_prompt_queued(&tau_proto::AgentPromptQueued {
            agent_id: agent.clone(),
            text: text.to_owned(),
            message_class,
            retain_on_user_cancel,
        });
    }
    renderer
        .watches
        .finished_provider_prompts
        .insert(active_prompt_id.clone());

    renderer.handle(&tau_proto::Event::UiCancelPrompt(
        tau_proto::UiCancelPrompt {
            session_id: tau_proto::SessionId::parse("s1").expect("valid session id"),
            target_agent_id: Some(agent.clone()),
            agent_prompt_id: Some(active_prompt_id),
        },
    ));

    assert_eq!(renderer.transcript.runtime.queued_user_blocks.len(), 1);
    let queued = &renderer.transcript.runtime.queued_user_blocks[0];
    assert_eq!(
        queued.text,
        tau_proto::OUTPUT_LENGTH_CONTINUATION_INSTRUCTION
    );
    assert_eq!(
        queued.message_class,
        tau_proto::PromptMessageClass::Internal
    );
    assert!(queued.id.is_none());
    assert!(queued.retain_on_user_cancel);
}

/// Marked side-agent preemption finishes its provider before termination and
/// must retain every queued projection because the harness retains that queue.
#[test]
fn marked_preemption_reconciliation_preserves_the_whole_queue() {
    let mut renderer = renderer_for_agent_id_tests();
    let agent = agent_id("main");
    renderer.selection.current_agent_id = Some(agent.clone());
    renderer.selection.displayed_agent_id = Some(agent.clone());
    renderer.handle_agent_prompt_queued(&tau_proto::AgentPromptQueued {
        agent_id: agent.clone(),
        text: tau_proto::OUTPUT_LENGTH_CONTINUATION_INSTRUCTION.to_owned(),
        message_class: tau_proto::PromptMessageClass::Internal,
        retain_on_user_cancel: true,
    });
    let preempted_prompt_id =
        tau_proto::AgentPromptId::parse("preempted").expect("valid prompt id");
    renderer.handle_agent_prompt_queued(&tau_proto::AgentPromptQueued {
        agent_id: agent.clone(),
        text: "retained after preemption".to_owned(),
        message_class: tau_proto::PromptMessageClass::User,
        retain_on_user_cancel: false,
    });
    renderer
        .watches
        .finished_provider_prompts
        .insert(preempted_prompt_id.clone());
    renderer.handle(&tau_proto::Event::AgentPromptTerminated(
        tau_proto::AgentPromptTerminated {
            agent_id: agent.clone(),
            agent_prompt_id: preempted_prompt_id.clone(),
            reason: tau_proto::AgentPromptTerminationReason::Canceled,
            originator: tau_proto::PromptOriginator::Extension {
                name: tau_proto::ExtensionName::parse("side-agent").expect("valid extension name"),
                query_id: "marked-preemption".to_owned(),
            },
            automatic_compaction_decision: None,
        },
    ));
    renderer.handle(&tau_proto::Event::UiCancelPrompt(
        tau_proto::UiCancelPrompt {
            session_id: tau_proto::SessionId::parse("s1").expect("valid session id"),
            target_agent_id: Some(agent),
            agent_prompt_id: Some(preempted_prompt_id),
        },
    ));
    assert_eq!(renderer.transcript.runtime.queued_user_blocks.len(), 2);
    assert_eq!(
        renderer.transcript.runtime.queued_user_blocks[1].text,
        "retained after preemption"
    );
}

/// Ordinary side-agent preemption terminates before its targeted cancellation
/// and must remove visible and hidden queue slots without touching another
/// agent. A later user submission must promote exactly once without stale
/// internal slots consuming its submission or start.
#[test]
fn ordinary_preemption_reconciliation_clears_all_target_queue_slots() {
    let mut renderer = renderer_for_agent_id_tests();
    let target = agent_id("main");
    let other = agent_id("other");
    renderer.selection.current_agent_id = Some(target.clone());
    renderer.selection.displayed_agent_id = Some(target.clone());

    for (text, message_class, retain_on_user_cancel) in [
        (
            tau_proto::OUTPUT_LENGTH_CONTINUATION_INSTRUCTION,
            tau_proto::PromptMessageClass::Internal,
            true,
        ),
        (
            "discarded visible",
            tau_proto::PromptMessageClass::User,
            false,
        ),
        (
            "ordinary internal",
            tau_proto::PromptMessageClass::Internal,
            false,
        ),
    ] {
        renderer.handle(&tau_proto::Event::AgentPromptQueued(
            tau_proto::AgentPromptQueued {
                agent_id: target.clone(),
                text: text.to_owned(),
                message_class,
                retain_on_user_cancel,
            },
        ));
    }
    renderer.handle(&tau_proto::Event::AgentPromptQueued(
        tau_proto::AgentPromptQueued {
            agent_id: other.clone(),
            text: "other agent remains queued".to_owned(),
            message_class: tau_proto::PromptMessageClass::Internal,
            retain_on_user_cancel: false,
        },
    ));
    let blocks_before_cancellation = visible_block_count(&mut renderer);

    let preempted = tau_proto::AgentPromptId::parse("ordinary-preempted").expect("valid prompt id");
    renderer.handle(&tau_proto::Event::AgentPromptTerminated(
        tau_proto::AgentPromptTerminated {
            agent_id: target.clone(),
            agent_prompt_id: preempted.clone(),
            reason: tau_proto::AgentPromptTerminationReason::Canceled,
            originator: tau_proto::PromptOriginator::Extension {
                name: tau_proto::ExtensionName::parse("side-agent").expect("valid extension name"),
                query_id: "ordinary-preemption".to_owned(),
            },
            automatic_compaction_decision: None,
        },
    ));
    renderer.handle(&tau_proto::Event::UiCancelPrompt(
        tau_proto::UiCancelPrompt {
            session_id: tau_proto::SessionId::parse("s1").expect("valid session id"),
            target_agent_id: Some(target.clone()),
            agent_prompt_id: Some(preempted),
        },
    ));

    assert!(renderer.transcript.runtime.queued_user_blocks.is_empty());
    assert_eq!(
        visible_block_count(&mut renderer),
        blocks_before_cancellation - 1,
        "ordinary preemption removes its discarded visible queue block"
    );
    let other_state = renderer
        .selection
        .agents_ui_state
        .get(&other)
        .expect("other agent snapshot");
    assert_eq!(other_state.transcript.runtime.queued_user_blocks.len(), 1);
    assert_eq!(
        other_state.transcript.runtime.queued_user_blocks[0].text,
        "other agent remains queued"
    );

    let blocks_before_submission = visible_block_count(&mut renderer);
    let fresh_text = "fresh after preemption";
    renderer.handle(&tau_proto::Event::AgentPromptQueued(
        tau_proto::AgentPromptQueued {
            agent_id: target.clone(),
            text: fresh_text.to_owned(),
            message_class: tau_proto::PromptMessageClass::User,
            retain_on_user_cancel: false,
        },
    ));
    renderer.handle(&tau_proto::Event::AgentPromptSubmitted(
        tau_proto::AgentPromptSubmitted {
            internal_content: None,
            delayed: false,
            inference_activation: false,
            agent_id: target.clone(),
            text: fresh_text.to_owned(),
            trusted_internal_spans: Vec::new(),
            message_class: tau_proto::PromptMessageClass::User,
            internal_kind: None,
            originator: tau_proto::PromptOriginator::User,
            submission_source: tau_proto::PromptSubmissionSource::HumanUi,
            display_name: None,
            ctx_id: None,
        },
    ));
    renderer.handle(&tau_proto::Event::AgentPromptStarted(
        tau_proto::AgentPromptStarted {
            compaction_recall_blob: None,
            agent_prompt_id: tau_proto::AgentPromptId::parse("fresh-prompt")
                .expect("valid prompt id"),
            agent_id: target,
            session_id: tau_proto::SessionId::parse("s1").expect("valid session id"),
            model: "test/model".parse().expect("valid model id"),
            model_params: Some(tau_proto::ModelParams::default()),
            outer_turn_id: None,
            operation: tau_proto::PromptOperation::Inference,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: None,
        },
    ));

    assert!(renderer.transcript.runtime.queued_user_blocks.is_empty());
    assert_eq!(
        visible_block_count(&mut renderer),
        blocks_before_submission + 1,
        "fresh submission produces one block and its start consumes no phantom slot"
    );
}

/// Untargeted cancellation has no prompt ownership evidence and must not alter
/// either visible or hidden queued projections.
#[test]
fn untargeted_cancel_reconciliation_is_a_noop() {
    let mut renderer = renderer_for_agent_id_tests();
    let agent = agent_id("main");
    renderer.selection.current_agent_id = Some(agent.clone());
    renderer.selection.displayed_agent_id = Some(agent.clone());
    renderer.handle_agent_prompt_queued(&tau_proto::AgentPromptQueued {
        agent_id: agent,
        text: "still queued".to_owned(),
        message_class: tau_proto::PromptMessageClass::User,
        retain_on_user_cancel: false,
    });

    renderer.handle(&tau_proto::Event::UiCancelPrompt(
        tau_proto::UiCancelPrompt {
            session_id: tau_proto::SessionId::parse("s1").expect("valid session id"),
            target_agent_id: None,
            agent_prompt_id: None,
        },
    ));

    assert_eq!(renderer.transcript.runtime.queued_user_blocks.len(), 1);
    assert_eq!(
        renderer.transcript.runtime.queued_user_blocks[0].text,
        "still queued"
    );
}

/// The borrowed final-text projector must match the removed eager-`String`
/// semantics for empty, single, multipart, mixed-role, and Unicode inputs while
/// reporting allocations at the exact concatenation site.
#[test]
fn final_text_projection_matches_eager_reference_and_observes_real_allocations() {
    use std::borrow::Cow;

    use tau_proto::{
        ContentPart, ContextItem, ContextRole, MessageItem, ReasoningTextItem, ReasoningTextKind,
    };

    let message = |role, content| {
        ContextItem::Message(MessageItem {
            provider_content: Vec::new(),
            role,
            content,
            phase: None,
            responses_raw_json: None,
        })
    };
    let items = [
        message(
            ContextRole::User,
            vec![ContentPart::Text {
                text: "ignored user".to_owned(),
            }],
        ),
        message(
            ContextRole::Assistant,
            vec![ContentPart::Text {
                text: String::new(),
            }],
        ),
        message(
            ContextRole::Assistant,
            vec![ContentPart::HarnessInternalText {
                authority: tau_proto::ContextAuthority::System,
                envelope: None,
                text: "single 🦀".to_owned(),
            }],
        ),
        ContextItem::ReasoningText(ReasoningTextItem {
            kind: ReasoningTextKind::Summary,
            text: "reason ".to_owned(),
        }),
        message(
            ContextRole::Assistant,
            vec![
                ContentPart::Text {
                    text: "\nsecond λ".to_owned(),
                },
                ContentPart::SyntheticCompactionSummary {
                    text: "\nthird".to_owned(),
                },
            ],
        ),
        ContextItem::ReasoningText(ReasoningTextItem {
            kind: ReasoningTextKind::Full,
            text: "λ".to_owned(),
        }),
    ];
    let eager_assistant = |items: &[ContextItem]| {
        let text = items
            .iter()
            .filter_map(|item| match item {
                ContextItem::Message(message) if message.role == ContextRole::Assistant => Some(
                    message
                        .content
                        .iter()
                        .map(content_part_text)
                        .collect::<String>(),
                ),
                _ => None,
            })
            .collect::<String>();
        (!text.is_empty()).then_some(text)
    };
    let eager_reasoning = |items: &[ContextItem]| {
        let text = items
            .iter()
            .filter_map(|item| match item {
                ContextItem::ReasoningText(reasoning) => Some(reasoning.text.as_str()),
                _ => None,
            })
            .collect::<String>();
        (!text.is_empty()).then_some(text)
    };

    for end in 0..=items.len() {
        let slice = &items[..end];
        let expected_assistant = eager_assistant(slice);
        let mut assistant_allocations = 0;
        let actual_assistant = assistant_text_from_output_items(slice, &mut assistant_allocations);
        assert_eq!(
            actual_assistant.as_deref(),
            expected_assistant.as_deref(),
            "assistant prefix ending at item {end}"
        );
        let assistant_parts = slice
            .iter()
            .filter_map(|item| match item {
                ContextItem::Message(message) if message.role == ContextRole::Assistant => {
                    Some(&message.content)
                }
                _ => None,
            })
            .flatten()
            .filter(|part| !content_part_text(part).is_empty())
            .count();
        assert_eq!(assistant_allocations, u64::from(assistant_parts > 1));
        if assistant_parts == 1 {
            assert!(matches!(actual_assistant, Some(Cow::Borrowed(_))));
        }

        let expected_reasoning = eager_reasoning(slice);
        let mut reasoning_allocations = 0;
        let actual_reasoning = reasoning_text_from_output_items(slice, &mut reasoning_allocations);
        assert_eq!(
            actual_reasoning.as_deref(),
            expected_reasoning.as_deref(),
            "reasoning prefix ending at item {end}"
        );
        let reasoning_parts = slice
            .iter()
            .filter(|item| {
                matches!(item, ContextItem::ReasoningText(reasoning) if !reasoning.text.is_empty())
            })
            .count();
        assert_eq!(reasoning_allocations, u64::from(reasoning_parts > 1));
        if reasoning_parts == 1 {
            assert!(matches!(actual_reasoning, Some(Cow::Borrowed(_))));
        }
    }

    let ContextItem::Message(multipart_message) = &items[4] else {
        panic!("multipart assistant fixture")
    };
    let eager_message = multipart_message
        .content
        .iter()
        .map(content_part_text)
        .collect::<String>();
    let mut message_allocations = 0;
    let projected_message =
        assistant_text_from_message_item(multipart_message, &mut message_allocations)
            .expect("assistant message projection");
    assert_eq!(projected_message.as_ref(), eager_message);
    assert_eq!(message_allocations, 1);
}

/// Submitted prompts must parse the caller's borrowed text and produce the
/// same styled block as the former temporary-owned parser input for every
/// supported prompt shape, OSC 8 mode, and built-in theme.
#[test]
fn submitted_prompt_parsing_borrows_raw_text_without_changing_styled_output() {
    let cases = [
        "",
        "plain prompt",
        "# heading\n*strong* and `code`",
        "- **list**\n```rust\nlet literal = \"**code**\";\n```\n| a | b |\n| --- | --- |\n| x | longer |",
        "Zażółć gęślą jaźń 👋",
        "[Tau](https://tau-agent.dev/guide)",
    ];

    for theme_name in tau_themes::theme::BUILTIN_THEME_NAMES {
        let theme =
            tau_themes::Theme::builtin_named(theme_name).expect("registered built-in theme");
        for osc8_links in [false, true] {
            let mut renderer = super::EventRenderer::new(
                tau_cli_term_raw::Term::new_virtual(
                    80,
                    24,
                    "> ",
                    Box::new(std::io::sink()),
                    tau_cli_term::CursorShape::Bar,
                )
                .1,
                tau_cli_term::CompletionData::new(),
                theme.clone(),
            );
            renderer.presentation.osc8_links = osc8_links;

            for text in cases {
                let previous_parser_input = text.to_owned();
                let parser_input_pointer = Rc::new(Cell::new(std::ptr::null()));
                let parser_input_length = Rc::new(Cell::new(0));
                let observed_pointer = Rc::clone(&parser_input_pointer);
                let observed_length = Rc::clone(&parser_input_length);
                super::set_submitted_prompt_parser_input_observer_for_test(Some(Box::new(
                    move |parser_input| {
                        observed_pointer.set(parser_input.as_ptr());
                        observed_length.set(parser_input.len());
                    },
                )));
                let expected = crate::markdown_render::markdown_prompt_block_with_osc8(
                    &theme,
                    tau_themes::names::USER_PROMPT,
                    renderer.resources.markers.submitted_prompt.clone(),
                    &previous_parser_input,
                    osc8_links,
                );
                let actual = renderer.submitted_prompt_block(tau_themes::names::USER_PROMPT, text);
                super::set_submitted_prompt_parser_input_observer_for_test(None);

                assert_eq!(
                    parser_input_pointer.get(),
                    text.as_ptr(),
                    "parser must borrow rather than clone text={text:?}"
                );
                assert_eq!(parser_input_length.get(), text.len());
                assert_eq!(
                    actual, expected,
                    "theme={theme_name}, text={text:?}, osc8_links={osc8_links}"
                );
            }
        }
    }
}

/// Promoting a queued submitted prompt must move its exact raw match state
/// after parsing rather than retaining a second full prompt allocation.
#[test]
fn promoted_submitted_prompt_retains_the_queued_raw_text_allocation() {
    let mut renderer = renderer_for_agent_id_tests();
    let queued = tau_proto::AgentPromptQueued {
        agent_id: agent_id("main"),
        text: "[link](https://tau-agent.dev/) Zażółć".to_owned(),
        message_class: tau_proto::PromptMessageClass::User,
        retain_on_user_cancel: false,
    };
    renderer.handle_agent_prompt_queued(&queued);
    let queued_pointer = renderer
        .transcript
        .runtime
        .queued_user_blocks
        .front()
        .expect("queued raw match state")
        .text
        .as_ptr();

    renderer.handle_agent_prompt_submitted(&tau_proto::AgentPromptSubmitted {
        internal_content: None,
        delayed: false,
        inference_activation: false,
        agent_id: agent_id("main"),
        text: queued.text.clone(),
        trusted_internal_spans: Vec::new(),
        message_class: tau_proto::PromptMessageClass::User,
        internal_kind: None,
        originator: tau_proto::PromptOriginator::User,
        submission_source: tau_proto::PromptSubmissionSource::HumanUi,
        display_name: None,
        ctx_id: None,
    });

    let retained = renderer
        .transcript
        .runtime
        .last_user_block
        .as_ref()
        .expect("promoted raw match state");
    assert_eq!(retained.1, queued.text);
    assert_eq!(
        retained.1.as_ptr(),
        queued_pointer,
        "the parser must borrow queued raw text and move it into exact-match state"
    );
}

/// This manual benchmark reports submitted-prompt parse work without treating
/// elapsed time as a correctness threshold.
#[test]
#[ignore = "manual submitted-prompt allocation benchmark"]
fn benchmark_submitted_prompt_borrowed_parser_input() {
    let renderer = renderer_for_agent_id_tests();
    let text = format!(
        "# prompt\n{}\n",
        "[Tau](https://tau-agent.dev/) ".repeat(256)
    );
    let started = Instant::now();
    let parser_input_full_copies = Rc::new(Cell::new(0));
    let parser_input_copy_bytes = Rc::new(Cell::new(0));
    let observed_full_copies = Rc::clone(&parser_input_full_copies);
    let observed_copy_bytes = Rc::clone(&parser_input_copy_bytes);
    let text_pointer = text.as_ptr();
    super::set_submitted_prompt_parser_input_observer_for_test(Some(Box::new(
        move |parser_input| {
            if parser_input.as_ptr() != text_pointer {
                observed_full_copies.set(observed_full_copies.get() + 1);
                observed_copy_bytes.set(observed_copy_bytes.get() + parser_input.len());
            }
        },
    )));
    for _ in 0..100 {
        let block = renderer.submitted_prompt_block(tau_themes::names::USER_PROMPT, &text);
        std::hint::black_box(block);
    }
    super::set_submitted_prompt_parser_input_observer_for_test(None);
    let previous_parser_input_copy_bytes = text.len() * 100;
    eprintln!(
        "submitted-prompt benchmark: parser_input=borrowed input_bytes={} iterations=100 parser_input_full_copies={} parser_input_copy_bytes={} previous_parser_input_copy_bytes={previous_parser_input_copy_bytes} avoided_parser_input_copy_bytes={} elapsed={:?}; no timing threshold",
        text.len(),
        parser_input_full_copies.get(),
        parser_input_copy_bytes.get(),
        previous_parser_input_copy_bytes.saturating_sub(parser_input_copy_bytes.get()),
        started.elapsed()
    );
}

use tau_cli_term::RendererDeliveryId;

/// Flush correlation admits every approved canonical presentation class while
/// excluding local redraws and provider-reported ingress variants.
#[test]
fn presentation_fact_classes_are_exactly_the_canonical_visible_set() {
    use super::PresentationFactClass as Class;

    let expected = [
        (
            tau_proto::EventName::AGENT_PROMPT_QUEUED,
            "agent.prompt_queued/prompt_queued",
            Class::PromptQueued,
        ),
        (
            tau_proto::EventName::AGENT_PROMPT_SUBMITTED,
            "agent.prompt_submitted/prompt_submitted",
            Class::PromptSubmitted,
        ),
        (
            tau_proto::EventName::AGENT_PROMPT_STEERED,
            "agent.prompt_steered/prompt_steered",
            Class::PromptSteered,
        ),
        (
            tau_proto::EventName::PROVIDER_RESPONSE_UPDATED,
            "provider.response_updated/response_updated",
            Class::ResponseUpdated,
        ),
        (
            tau_proto::EventName::PROVIDER_RESPONSE_FINISHED,
            "provider.response_finished/response_finished",
            Class::ResponseFinished,
        ),
        (
            tau_proto::EventName::AGENT_PROMPT_TERMINATED,
            "agent.prompt_terminated/prompt_terminated",
            Class::PromptTerminated,
        ),
    ];
    for (event_name, stable_name, class) in expected {
        assert_eq!(presentation_fact_name(&event_name), Some(class));
        assert_eq!(class.label(), stable_name);
    }
    assert_eq!(
        presentation_fact_name(&tau_proto::EventName::PROVIDER_RESPONSE_UPDATED_REPORTED),
        None
    );
    assert_eq!(
        presentation_fact_name(&tau_proto::EventName::UI_CANCEL_PROMPT),
        None
    );
    assert_eq!(
        presentation_fact_name(&tau_proto::EventName::TERM_BELL),
        None
    );
}

/// If steering replaces a queued row before the redraw worker can capture
/// it, the flushed frame must not claim to have shown the queued state.
#[test]
fn steering_before_redraw_flushes_only_steered_receipt() {
    const CHILD: &str = "TAU_TEST_STEERING_RECEIPT_CHILD";
    if std::env::var_os(CHILD).is_none() {
        // Isolate the global subscriber so the raw redraw thread sees it
        // without modifying the tracing subscriber of other tests.
        let output = Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "event_renderer::tests::steering_before_redraw_flushes_only_steered_receipt",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .expect("steering receipt test process");
        let logs = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "{logs}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let receipts = logs
            .lines()
            .filter(|line| {
                line.contains("selected presentation mutation frame written and flushed")
            })
            .collect::<Vec<_>>();
        assert_eq!(receipts.len(), 1, "{logs}");
        assert!(receipts[0].contains("delivery_id=2"), "{logs}");
        assert!(
            receipts[0].contains("agent.prompt_steered/prompt_steered"),
            "{logs}"
        );
        return;
    }

    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_env_filter("tau_cli_term_raw::frontend_progress=trace")
        .init();
    let (_term, handle, vt) = crate::tests::setup(100, 24);
    let mut renderer = crate::tests::marker_test_renderer(handle.clone());
    let agent_id = agent_id("main");
    renderer.switch_agent(agent_id.clone());
    let text = "steering replacement";
    handle.with_redraw_suppressed(|| {
        renderer.handle_socket_delivery(
            &tau_proto::Event::AgentPromptQueued(tau_proto::AgentPromptQueued {
                agent_id: agent_id.clone(),
                text: text.to_owned(),
                message_class: tau_proto::PromptMessageClass::User,
                retain_on_user_cancel: false,
            }),
            tau_proto::UnixMicros::new(1),
            RendererDeliveryId::new(1),
        );
        renderer.handle_socket_delivery(
            &tau_proto::Event::AgentPromptSteered(tau_proto::AgentPromptSteered {
                internal_content: None,
                delayed: false,
                self_compaction_terminal: None,
                inference_activation: false,
                submission_source: tau_proto::PromptSubmissionSource::HumanUi,
                agent_id,
                text: text.to_owned(),
                trusted_internal_spans: Vec::new(),
                message_class: tau_proto::PromptMessageClass::User,
                internal_kind: None,
                ctx_id: None,
            }),
            tau_proto::UnixMicros::new(2),
            RendererDeliveryId::new(2),
        );
    });
    handle.redraw_sync();
    assert!(vt.screen_contains(100, text));
    assert!(!vt.screen_contains(100, "steering replacement (queued)"));
}

/// Selected user-visible prompt folds register mutations, while internal
/// no-visible-change folds and off-screen agent folds remain ineligible.
#[test]
fn presentation_mutation_eligibility_excludes_hidden_and_no_change_folds() {
    use super::PresentationFactClass as Class;
    let mut renderer = renderer_for_agent_id_tests();
    renderer
        .resources
        .handle
        .force_selected_delivery_tracking_for_test();
    renderer.selection.current_agent_id = Some(agent_id("visible"));
    renderer.selection.displayed_agent_id = Some(agent_id("visible"));
    let queued = |agent: &str, message_class| {
        tau_proto::Event::AgentPromptQueued(tau_proto::AgentPromptQueued {
            agent_id: agent_id(agent),
            text: "prompt".to_owned(),
            message_class,
            retain_on_user_cancel: false,
        })
    };

    renderer.handle_socket_delivery(
        &queued("visible", tau_proto::PromptMessageClass::User),
        tau_proto::UnixMicros::new(1),
        RendererDeliveryId::new(1),
    );
    assert!(renderer.resources.handle.selected_delivery_mutated());

    renderer.handle_socket_delivery(
        &queued("visible", tau_proto::PromptMessageClass::Internal),
        tau_proto::UnixMicros::new(2),
        RendererDeliveryId::new(2),
    );
    assert!(!renderer.resources.handle.selected_delivery_mutated());
    let observations = renderer
        .resources
        .handle
        .presentation_observations_for_test();
    assert_eq!(observations.len(), 1);
    assert_eq!(observations[0].delivery_id.get(), 1);
    assert_eq!(observations[0].class, Class::PromptQueued);

    renderer.handle_socket_delivery(
        &queued("hidden", tau_proto::PromptMessageClass::User),
        tau_proto::UnixMicros::new(3),
        RendererDeliveryId::new(3),
    );
    assert!(!renderer.resources.handle.selected_delivery_mutated());
    let observations = renderer
        .resources
        .handle
        .presentation_observations_for_test();
    assert_eq!(observations.len(), 1);
    assert_eq!(observations[0].delivery_id.get(), 1);
    assert_eq!(observations[0].class, Class::PromptQueued);
}

/// Without TRACE interest, socket delivery must bypass delta accounting and
/// post-fold registration entirely.
#[test]
fn disabled_presentation_trace_bypasses_registration_seam() {
    let mut renderer = renderer_for_agent_id_tests();
    renderer.selection.current_agent_id = Some(agent_id("visible"));
    renderer.selection.displayed_agent_id = Some(agent_id("visible"));
    renderer.handle_socket_delivery(
        &tau_proto::Event::AgentPromptQueued(tau_proto::AgentPromptQueued {
            agent_id: agent_id("visible"),
            text: "prompt".to_owned(),
            message_class: tau_proto::PromptMessageClass::User,
            retain_on_user_cancel: false,
        }),
        tau_proto::UnixMicros::new(1),
        RendererDeliveryId::new(1),
    );
    assert!(!renderer.resources.handle.selected_delivery_mutated());
    assert!(
        renderer
            .resources
            .handle
            .presentation_observations_for_test()
            .is_empty()
    );
}

#[test]
fn selected_output_mutations_only_count_for_tracked_deliveries() {
    let mut renderer = renderer_for_agent_id_tests();
    let handle = &mut renderer.resources.handle;
    for track in [true, false] {
        handle.begin_selected_delivery(track);
        handle.print_output("printed", tau_cli_term::StyledBlock::new("printed row"));
        assert_eq!(handle.selected_delivery_mutated(), track);

        let snapshot = handle.take_output_snapshot();
        handle.begin_selected_delivery(track);
        handle.replace_output_snapshot(snapshot);
        assert_eq!(handle.selected_delivery_mutated(), track);

        let id = handle.new_block("history", tau_cli_term::StyledBlock::new("history row"));
        handle.begin_selected_delivery(track);
        handle.push_history(id);
        assert_eq!(handle.selected_delivery_mutated(), track);
    }
}

/// Repeating an empty response update against an existing pending row must not
/// claim a presentation delta merely because the renderer called `set_block`.
#[test]
fn presentation_mutation_eligibility_rejects_same_value_block_updates() {
    use super::PresentationFactClass as Class;
    let mut renderer = renderer_for_agent_id_tests();
    renderer
        .resources
        .handle
        .force_selected_delivery_tracking_for_test();
    renderer.selection.current_agent_id = Some(agent_id("visible"));
    renderer.selection.displayed_agent_id = Some(agent_id("visible"));
    let update = tau_proto::Event::ProviderResponseUpdated(tau_proto::ProviderResponseUpdated {
        agent_prompt_id: tau_proto::AgentPromptId::parse("prompt-no-op").expect("valid prompt id"),
        agent_id: agent_id("visible"),
        deltas: Vec::new(),
        compaction: None,
        status: None,
        response_stats: None,
        originator: tau_proto::PromptOriginator::User,
    });

    renderer.handle_socket_delivery(
        &update,
        tau_proto::UnixMicros::new(1),
        RendererDeliveryId::new(1),
    );
    assert!(renderer.resources.handle.selected_delivery_mutated());
    let redraws_after_first_update = renderer.redraw_request_count_for_test();
    renderer.handle_socket_delivery(
        &update,
        tau_proto::UnixMicros::new(2),
        RendererDeliveryId::new(2),
    );
    assert!(!renderer.resources.handle.selected_delivery_mutated());
    assert_eq!(
        renderer.redraw_request_count_for_test(),
        redraws_after_first_update,
        "an already-rendered empty update must not request another redraw"
    );
    let observations = renderer
        .resources
        .handle
        .presentation_observations_for_test();
    assert_eq!(observations.len(), 1);
    assert_eq!(observations[0].class, Class::ResponseUpdated);
}

/// Canonical provider updates keep a prompt's owner and watch activity stable
/// across repeated response shapes, while late ownership and compatibility
/// rehomes still move it exactly once.
#[test]
fn response_update_activation_is_idempotent_across_routing_shapes() {
    let agent_a = agent_id("agent-a");
    let agent_b = agent_id("agent-b");
    let agent_c = agent_id("agent-c");
    let prompt_id = tau_proto::AgentPromptId::parse("ap-agent-b-42").expect("valid prompt id");
    let response_update = |agent_id: tau_proto::AgentId| {
        tau_proto::Event::ProviderResponseUpdated(tau_proto::ProviderResponseUpdated {
            agent_prompt_id: prompt_id.clone(),
            agent_id,
            deltas: Vec::new(),
            compaction: None,
            status: None,
            response_stats: None,
            originator: tau_proto::PromptOriginator::User,
        })
    };

    let mut live = renderer_for_agent_id_tests();
    live.selection.current_agent_id = Some(agent_a.clone());
    live.selection.displayed_agent_id = Some(agent_a.clone());
    live.watches
        .watched_agents
        .insert(agent_a.clone(), vec![agent_b.clone(), agent_c.clone()]);

    let mut status = response_update(agent_b.clone());
    let tau_proto::Event::ProviderResponseUpdated(status_update) = &mut status else {
        unreachable!("response update constructor")
    };
    status_update.status = Some(tau_proto::ProviderResponseStatusUpdate {
        text: "retrying".to_owned(),
        clear_response: false,
        retry: None,
        native_tool: None,
    });
    live.handle(&status);
    let redraws_after_activation = live.redraw_request_count_for_test();
    assert_eq!(
        live.event_owners.prompt_agents.get(&prompt_id),
        Some(&agent_b),
        "a late status update adopts its canonical owner"
    );
    assert_eq!(
        live.watches.active_agent_prompts.get(&agent_b),
        Some(&HashSet::from([prompt_id.clone()])),
        "the selected watcher sees the hidden worker as active"
    );

    for repeated in [&status, &status] {
        live.handle(repeated);
    }
    assert_eq!(
        live.redraw_request_count_for_test(),
        redraws_after_activation,
        "identical hidden status updates do not rebuild selected watch rows"
    );

    let mut content = response_update(agent_b.clone());
    let tau_proto::Event::ProviderResponseUpdated(content_update) = &mut content else {
        unreachable!("response update constructor")
    };
    content_update
        .deltas
        .push(tau_proto::ProviderResponseTextDelta::Message {
            output_index: 0,
            text: "worker output".to_owned(),
            phase: None,
        });
    let mut compaction = response_update(agent_b.clone());
    let tau_proto::Event::ProviderResponseUpdated(compaction_update) = &mut compaction else {
        unreachable!("response update constructor")
    };
    compaction_update.compaction = Some(tau_proto::ProviderResponseCompactionUpdate {
        current: None,
        total: None,
        status: tau_proto::ProviderResponseCompactionStatus::Started,
        original_input_tokens: Some(42),
        compaction_output_tokens: None,
    });
    for update in [&content, &compaction] {
        live.handle(update);
        assert_eq!(
            live.redraw_request_count_for_test(),
            redraws_after_activation,
            "hidden content and compaction retain their own transcript without rebuilding A's rows"
        );
    }

    let mut rehome = response_update(agent_c.clone());
    let tau_proto::Event::ProviderResponseUpdated(rehome_update) = &mut rehome else {
        unreachable!("response update constructor")
    };
    rehome_update
        .deltas
        .push(tau_proto::ProviderResponseTextDelta::Message {
            output_index: 1,
            text: "rehome".to_owned(),
            phase: None,
        });
    live.handle(&rehome);
    assert_eq!(
        live.event_owners.prompt_agents.get(&prompt_id),
        Some(&agent_c),
        "a visible-content compatibility update rehomes the prompt"
    );
    assert!(
        !live.watches.active_agent_prompts.contains_key(&agent_b)
            && live
                .watches
                .active_agent_prompts
                .get(&agent_c)
                .is_some_and(|prompts| prompts.contains(&prompt_id)),
        "a rehome removes only the old owner before activating the new one"
    );
    assert!(
        live.redraw_request_count_for_test() > redraws_after_activation,
        "a real activity transition rebuilds the selected watch row"
    );

    let terminal = tau_proto::Event::AgentPromptTerminated(tau_proto::AgentPromptTerminated {
        agent_id: agent_c.clone(),
        agent_prompt_id: prompt_id.clone(),
        reason: tau_proto::AgentPromptTerminationReason::Stale,
        originator: tau_proto::PromptOriginator::User,
        automatic_compaction_decision: None,
    });
    live.handle(&terminal);
    let redraws_after_terminal = live.redraw_request_count_for_test();
    let late_stats = response_update(agent_c.clone());
    live.handle(&late_stats);
    assert!(
        live.watches.active_agent_prompts.is_empty()
            && live.watches.terminal_agent_prompts.contains(&prompt_id),
        "a stale terminal update cannot resurrect prompt activity"
    );
    assert_eq!(
        live.redraw_request_count_for_test(),
        redraws_after_terminal,
        "a terminal-guarded no-op does not redraw selected watch rows"
    );

    let mut cold_replay = renderer_for_agent_id_tests();
    cold_replay.selection.current_agent_id = Some(agent_a.clone());
    cold_replay.selection.displayed_agent_id = Some(agent_a.clone());
    cold_replay
        .watches
        .watched_agents
        .insert(agent_a.clone(), vec![agent_b.clone(), agent_c.clone()]);
    for event in [
        &status,
        &content,
        &compaction,
        &rehome,
        &terminal,
        &late_stats,
    ] {
        cold_replay.handle(event);
    }
    assert_eq!(
        cold_replay.event_owners.prompt_agents, live.event_owners.prompt_agents,
        "cold replay retains the live owner after repeated updates and rehome"
    );
    assert_eq!(
        cold_replay.watches.active_agent_prompts, live.watches.active_agent_prompts,
        "cold replay retains the live terminal activity state"
    );

    let mut no_agent = renderer_for_agent_id_tests();
    let unknown = tau_proto::AgentPromptId::parse("prompt-late").expect("valid prompt id");
    let late = tau_proto::Event::ProviderResponseUpdated(tau_proto::ProviderResponseUpdated {
        agent_prompt_id: unknown.clone(),
        agent_id: agent_b.clone(),
        deltas: Vec::new(),
        compaction: None,
        status: None,
        response_stats: None,
        originator: tau_proto::PromptOriginator::User,
    });
    no_agent.handle(&late);
    let no_agent_redraws = no_agent.redraw_request_count_for_test();
    no_agent.handle(&late);
    assert_eq!(
        no_agent.event_owners.prompt_agents.get(&unknown),
        Some(&agent_b),
        "a no-agent late update adopts ownership before generic routing"
    );
    assert_eq!(
        no_agent.redraw_request_count_for_test(),
        no_agent_redraws,
        "an already-rendered no-agent no-op does not redraw"
    );
}

/// Repeated progress for one prompt must not consume another optimistic
/// submission that still needs its own prompt lifecycle.
#[test]
fn repeated_prompt_start_preserves_other_optimistic_submission() {
    let first = tau_proto::AgentPromptId::parse("prompt-first").expect("valid prompt id");
    let second = tau_proto::AgentPromptId::parse("prompt-second").expect("valid prompt id");
    let mut activity = AgentActivity::default();

    activity.mark_optimistic_submission();
    activity.mark_optimistic_submission();
    activity.start_prompt(&first);
    activity.start_prompt(&first);
    activity.finish_prompt(&first, &[]);
    assert!(
        activity.is_in_progress(),
        "the second optimistic submission remains active after duplicate progress"
    );

    activity.start_prompt(&second);
    activity.finish_prompt(&second, &[]);
    assert!(
        !activity.is_in_progress(),
        "finishing the second prompt clears the remaining optimistic submission"
    );
}

/// Every allowlisted canonical fact must drive the real selected renderer fold
/// to an actual presentation delta; predecessor setup also exercises both
/// invalidating prompt and response terminal shapes.
#[test]
fn presentation_mutation_eligibility_covers_every_canonical_fold() {
    use tau_proto::{
        AgentPromptId, AgentPromptSteered, AgentPromptSubmitted, AgentPromptTerminated,
        AgentPromptTerminationReason, ContextRecoveryDisposition, OutputLengthDisposition,
        PromptOriginator, PromptSubmissionSource, ProviderResponseFinished, ProviderStopReason,
    };

    use super::PresentationFactClass as Class;

    let mut renderer = renderer_for_agent_id_tests();
    renderer
        .resources
        .handle
        .force_selected_delivery_tracking_for_test();
    renderer.selection.current_agent_id = Some(agent_id("visible"));
    renderer.selection.displayed_agent_id = Some(agent_id("visible"));
    let prompt_id = || AgentPromptId::parse("presentation-fold").expect("valid prompt id");
    let queued = tau_proto::Event::AgentPromptQueued(tau_proto::AgentPromptQueued {
        agent_id: agent_id("visible"),
        text: "prompt".to_owned(),
        message_class: tau_proto::PromptMessageClass::User,
        retain_on_user_cancel: false,
    });
    let submitted = tau_proto::Event::AgentPromptSubmitted(AgentPromptSubmitted {
        internal_content: None,
        delayed: false,
        inference_activation: false,
        agent_id: agent_id("visible"),
        text: "prompt".to_owned(),
        trusted_internal_spans: Vec::new(),
        message_class: tau_proto::PromptMessageClass::User,
        internal_kind: None,
        originator: PromptOriginator::User,
        submission_source: PromptSubmissionSource::HumanUi,
        display_name: None,
        ctx_id: None,
    });
    let steered = tau_proto::Event::AgentPromptSteered(AgentPromptSteered {
        internal_content: None,
        delayed: false,
        self_compaction_terminal: None,
        inference_activation: false,
        submission_source: PromptSubmissionSource::HumanUi,
        agent_id: agent_id("visible"),
        text: "steer".to_owned(),
        trusted_internal_spans: Vec::new(),
        message_class: tau_proto::PromptMessageClass::User,
        internal_kind: None,
        ctx_id: None,
    });
    let update = tau_proto::Event::ProviderResponseUpdated(tau_proto::ProviderResponseUpdated {
        agent_prompt_id: prompt_id(),
        agent_id: agent_id("visible"),
        deltas: Vec::new(),
        compaction: None,
        status: None,
        response_stats: None,
        originator: PromptOriginator::User,
    });
    let finished = tau_proto::Event::ProviderResponseFinished(ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,
        agent_prompt_id: prompt_id(),
        agent_id: agent_id("visible"),
        output_items: Vec::new(),
        stop_reason: ProviderStopReason::EndTurn,
        error: None,
        failure_kind: None,
        context_limit_telemetry: None,
        interrupted_retry: false,
        accepted_trailer_text: Vec::new(),
        full_tool_call_displays: Vec::new(),
        streamed_tool_items: Vec::new(),
        final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
        recovery_disposition: ContextRecoveryDisposition::None,
        output_length_disposition: OutputLengthDisposition::None,
        originator: PromptOriginator::User,
        usage: None,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
    });
    let terminated = tau_proto::Event::AgentPromptTerminated(AgentPromptTerminated {
        automatic_compaction_decision: None,
        agent_id: agent_id("visible"),
        agent_prompt_id: AgentPromptId::parse("presentation-terminated").expect("valid prompt id"),
        reason: AgentPromptTerminationReason::Canceled,
        originator: PromptOriginator::User,
    });

    for (delivery_id, event) in [
        (1, &queued),
        (2, &submitted),
        (3, &steered),
        (4, &update),
        (5, &finished),
    ] {
        renderer.handle_socket_delivery(
            event,
            tau_proto::UnixMicros::new(delivery_id),
            RendererDeliveryId::new(delivery_id),
        );
        assert!(
            renderer.resources.handle.selected_delivery_mutated(),
            "{} must change selected presentation",
            event.name()
        );
    }
    let termination_update =
        tau_proto::Event::ProviderResponseUpdated(tau_proto::ProviderResponseUpdated {
            agent_prompt_id: AgentPromptId::parse("presentation-terminated")
                .expect("valid prompt id"),
            agent_id: agent_id("visible"),
            deltas: Vec::new(),
            compaction: None,
            status: None,
            response_stats: None,
            originator: PromptOriginator::User,
        });
    renderer.handle_socket_delivery(
        &termination_update,
        tau_proto::UnixMicros::new(6),
        RendererDeliveryId::new(6),
    );
    renderer.handle_socket_delivery(
        &terminated,
        tau_proto::UnixMicros::new(7),
        RendererDeliveryId::new(7),
    );
    assert!(renderer.resources.handle.selected_delivery_mutated());
    let observations = renderer
        .resources
        .handle
        .presentation_observations_for_test();
    let expected = [
        (1, Class::PromptQueued, false),
        (2, Class::PromptSubmitted, true),
        (3, Class::PromptSteered, true),
        (4, Class::ResponseUpdated, false),
        (5, Class::ResponseFinished, true),
        (6, Class::ResponseUpdated, false),
        (7, Class::PromptTerminated, true),
    ];
    assert_eq!(observations.len(), expected.len());
    for (observation, (delivery_id, class, capture_suppressed)) in observations.iter().zip(expected)
    {
        assert_eq!(observation.delivery_id.get(), delivery_id);
        assert_eq!(observation.class, class);
        assert_eq!(observation.fact, class.opaque_fact());
        assert_eq!(observation.capture_suppressed, capture_suppressed);
    }
}

fn blocker_started(tool_name: &str, call_id: &str, action: &str) -> tau_proto::ToolStarted {
    tau_proto::ToolStarted {
        model_visible_name: None,
        parent_call_id: None,
        invocation_policy: tau_proto::ToolInvocationPolicy::default(),
        call_id: call_id.into(),
        tool_name: tau_proto::ToolName::new(tool_name),
        arguments: tau_proto::CborValue::Map(vec![
            (
                tau_proto::CborValue::Text("action".to_owned()),
                tau_proto::CborValue::Text(action.to_owned()),
            ),
            (
                tau_proto::CborValue::Text("description".to_owned()),
                tau_proto::CborValue::Text("private blocker payload".to_owned()),
            ),
        ]),
        agent_id: agent_id("blocker-agent"),
        originator: tau_proto::PromptOriginator::User,
    }
}

fn blocker_result(tool_name: &str, call_id: &str) -> tau_proto::ToolResultDisplay {
    tau_proto::ToolResultDisplay {
        call_id: call_id.into(),
        tool_name: tau_proto::ToolName::new(tool_name),
        tool_type: tau_proto::ToolType::Function,
        kind: tau_proto::ToolResultKind::Final,
        display: Some(tau_proto::ToolUseState {
            args: "unrelated result descriptor".to_owned(),
            ..Default::default()
        }),
        originator: tau_proto::PromptOriginator::User,
    }
}

fn blocker_error(tool_name: &str, call_id: &str) -> tau_proto::ToolError {
    tau_proto::ToolError {
        captured_output: None,
        presentation: Default::default(),
        call_id: call_id.into(),
        tool_name: tau_proto::ToolName::new(tool_name),
        tool_type: tau_proto::ToolType::Function,
        message: "private blocker failure".to_owned(),
        details: None,
        display: Some(tau_proto::ToolUseState {
            args: "unrelated error descriptor".to_owned(),
            ..Default::default()
        }),
        originator: tau_proto::PromptOriginator::User,
    }
}

fn rendered_tool_header(display: &crate::tool_render::ToolCallDisplay) -> String {
    crate::tool_render::render_tool_block(&crate::tests::cli_test_theme(), display, true)
        .priority_line_content()
        .expect("tool header")
        .layout(120)
        .iter()
        .map(|cell| cell.ch)
        .collect::<String>()
        .trim_end()
        .to_owned()
}

fn rendered_tool_block_text(display: &crate::tool_render::ToolCallDisplay) -> String {
    let block =
        crate::tool_render::render_tool_block(&crate::tests::cli_test_theme(), display, true);
    let header: String = block
        .priority_line_content()
        .expect("tool header")
        .layout(120)
        .iter()
        .map(|cell| cell.ch)
        .collect();
    let body: String = block
        .priority_line_body_content()
        .into_iter()
        .flat_map(|body| body.spans())
        .map(|span| span.text.as_str())
        .collect();
    format!("{header}{body}")
}

/// Large changed-file terminals retain one rich payload, preserve the legacy
/// header exactly, and move that payload unchanged into reprojectable history.
#[test]
fn large_diff_terminals_retain_one_payload_with_exact_legacy_header() {
    fn payload(bytes: usize, path: &str) -> tau_proto::ToolUsePayload {
        tau_proto::ToolUsePayload::Diffs {
            files: vec![tau_proto::FileDiffSummary {
                path: path.to_owned(),
                diff: tau_proto::DiffSummary {
                    added: 1,
                    removed: 1,
                    hunks: vec![tau_proto::DiffHunk {
                        old_start: 1,
                        old_count: 1,
                        new_start: 1,
                        new_count: 1,
                        lines: vec![
                            tau_proto::DiffLine::Remove {
                                text: "old".to_owned(),
                            },
                            tau_proto::DiffLine::Add {
                                text: "x".repeat(bytes),
                            },
                        ],
                    }],
                },
            }],
        }
    }

    fn large_text(payload: &tau_proto::ToolUsePayload) -> &str {
        let tau_proto::ToolUsePayload::Diffs { files } = payload else {
            panic!("path-labelled diff");
        };
        let tau_proto::DiffLine::Add { text } = &files[0].diff.hunks[0].lines[1] else {
            panic!("large added line");
        };
        text
    }

    for (bytes, status) in [
        (1024 * 1024, tau_proto::ToolUseStatus::Warning),
        (4 * 1024 * 1024, tau_proto::ToolUseStatus::Success),
    ] {
        let descriptor = tau_proto::ToolUseState {
            args: format!("src/{bytes}.rs"),
            info_chips: vec!["partial-change".to_owned()],
            status,
            status_text: if status == tau_proto::ToolUseStatus::Warning {
                "partial".to_owned()
            } else {
                "producer-status-is-normalized".to_owned()
            },
            payload: Some(payload(bytes, &format!("src/{bytes}.rs"))),
            ..Default::default()
        };
        let rich_payload = descriptor.payload.as_ref().expect("rich diff");
        let display = super::EventRenderer::tool_result_display(
            &tau_proto::ToolName::new("edit"),
            Some(&descriptor),
            Some(rich_payload),
        );
        {
            let legacy_descriptor = super::normalize_terminal_tool_use_state(
                descriptor.clone(),
                super::TerminalToolOutcome::Result,
            );
            let legacy_display =
                crate::tool_render::render_tool_use_state("edit", &legacy_descriptor);
            assert_eq!(
                rendered_tool_header(&display),
                rendered_tool_header(&legacy_display),
                "payload ownership must not alter visible terminal metadata"
            );
            for width in [36, 120] {
                let current = crate::tool_render::render_tool_block(
                    &crate::tests::cli_test_theme(),
                    &display,
                    true,
                )
                .priority_line_content()
                .expect("current header")
                .layout(width);
                let legacy = crate::tool_render::render_tool_block(
                    &crate::tests::cli_test_theme(),
                    &legacy_display,
                    true,
                )
                .priority_line_content()
                .expect("legacy header")
                .layout(width);
                assert_eq!(current, legacy, "width {width} header cells and styles");
            }
        }
        assert!(
            display.payload.is_none(),
            "the lightweight history header must not retain the rich payload"
        );

        let retained_payload = rich_payload.clone();
        let expected_pointer = large_text(&retained_payload).as_ptr();
        let mut renderer = renderer_for_agent_id_tests();
        renderer.record_tool_result_block(None, display, Some(retained_payload));
        let entry = renderer
            .transcript
            .history
            .diff_blocks
            .last()
            .expect("diff history entry");
        assert_eq!(
            large_text(&entry.diff).as_ptr(),
            expected_pointer,
            "history must move rather than clone its uniquely owned payload"
        );
        assert_eq!(large_text(&entry.diff).len(), bytes);
        assert!(entry.display.payload.is_none());

        let replacements = renderer.block_replacement_count_for_test();
        renderer.set_diffs_expanded(true);
        assert_eq!(
            renderer.block_replacement_count_for_test(),
            replacements + 1
        );
        let entry = &renderer.transcript.history.diff_blocks[0];
        let expanded = renderer.render_diff_history_block(&entry.display, &entry.diff);
        let expanded_text: String = expanded
            .priority_line_body_content()
            .expect("expanded diff body")
            .spans()
            .iter()
            .map(|span| span.text.as_str())
            .collect();
        assert!(expanded_text.starts_with(&format!("--- src/{bytes}.rs")));
        assert!(expanded_text.contains(&format!("+{}", "x".repeat(bytes))));
        renderer.set_diffs_expanded(false);
        let entry = &renderer.transcript.history.diff_blocks[0];
        let collapsed = renderer.render_diff_history_block(&entry.display, &entry.diff);
        assert!(
            collapsed
                .priority_line_body_content()
                .is_none_or(|body| body.spans().is_empty()),
            "collapsed reprojection omits rich diff rows"
        );
        assert_eq!(
            large_text(&renderer.transcript.history.diff_blocks[0].diff).as_ptr(),
            expected_pointer,
            "settings reprojection must continue borrowing the one retained payload"
        );
    }
}

/// Raw background completion dispatch borrows the large presentation DTO,
/// retains the diff once even while hidden, and keeps it available for later
/// full and expanded settings reprojection.
#[test]
fn hidden_background_diff_moves_through_borrowed_terminal_projection() {
    let bytes = 2 * 1024 * 1024;
    let large_line = "b".repeat(bytes);
    let source_pointer = large_line.as_ptr();
    let event = tau_proto::Event::ToolBackgroundResult(tau_proto::ToolBackgroundResult {
        provider_content: Vec::new(),
        captured_output: None,
        call_id: "large-background-diff".into(),
        tool_name: tau_proto::ToolName::new("edit"),
        tool_type: tau_proto::ToolType::Function,
        result: tau_proto::CborValue::Null,
        display: Some(tau_proto::ToolUseState {
            args: "src/background.rs".to_owned(),
            status: tau_proto::ToolUseStatus::Warning,
            status_text: "partial".to_owned(),
            payload: Some(tau_proto::ToolUsePayload::Diff(tau_proto::DiffSummary {
                added: 1,
                removed: 0,
                hunks: vec![tau_proto::DiffHunk {
                    old_start: 1,
                    old_count: 0,
                    new_start: 1,
                    new_count: 1,
                    lines: vec![tau_proto::DiffLine::Add { text: large_line }],
                }],
            })),
            ..Default::default()
        }),
        originator: tau_proto::PromptOriginator::User,
    });

    let observed_pointer = Rc::new(Cell::new(std::ptr::null()));
    let observed_pointer_for_hook = Rc::clone(&observed_pointer);
    super::set_tool_terminal_descriptor_observer_for_test(Some(Box::new(
        move |descriptor, _details| {
            let Some(tau_proto::ToolUseState {
                payload: Some(tau_proto::ToolUsePayload::Diff(summary)),
                ..
            }) = descriptor
            else {
                return;
            };
            let tau_proto::DiffLine::Add { text } = &summary.hunks[0].lines[0] else {
                return;
            };
            observed_pointer_for_hook.set(text.as_ptr());
        },
    )));
    let mut renderer = renderer_for_agent_id_tests();
    renderer.set_show_tools(path_tau_config_settings::ShowTools::Off);
    assert!(renderer.handle_tool_events(&event, tau_proto::UnixMicros::new(7)));
    super::set_tool_terminal_descriptor_observer_for_test(None);
    assert_eq!(
        observed_pointer.get(),
        source_pointer,
        "raw background dispatch must pass the event descriptor directly"
    );
    assert!(renderer.transcript.history.tool_history.is_empty());
    assert_eq!(renderer.transcript.history.diff_blocks.len(), 1);

    let entry = &renderer.transcript.history.diff_blocks[0];
    assert!(entry.display.payload.is_none());
    assert_eq!(
        rendered_tool_header(&entry.display),
        "edit src/background.rs +1 partial"
    );
    let tau_proto::ToolUsePayload::Diff(summary) = &entry.diff else {
        panic!("single-file diff");
    };
    let tau_proto::DiffLine::Add { text } = &summary.hunks[0].lines[0] else {
        panic!("added line");
    };
    assert_eq!(text.len(), bytes);
    assert_ne!(
        text.as_ptr(),
        source_pointer,
        "retained history needs one copy independent of borrowed input"
    );
    let retained_pointer = text.as_ptr();
    drop(event);

    let replacements = renderer.block_replacement_count_for_test();
    renderer.set_show_tools(path_tau_config_settings::ShowTools::Full);
    assert_eq!(
        renderer.block_replacement_count_for_test(),
        replacements + 1
    );
    let entry = &renderer.transcript.history.diff_blocks[0];
    let collapsed = renderer.render_diff_history_block(&entry.display, &entry.diff);
    assert!(
        collapsed
            .priority_line_body_content()
            .is_none_or(|body| body.spans().is_empty()),
        "Off to Full publishes the collapsed header without diff rows"
    );

    let replacements = renderer.block_replacement_count_for_test();
    renderer.set_diffs_expanded(true);
    assert_eq!(
        renderer.block_replacement_count_for_test(),
        replacements + 1
    );
    assert_eq!(
        renderer.transcript.history.diff_blocks[0].display.payload,
        None
    );
    let entry = &renderer.transcript.history.diff_blocks[0];
    let expanded = renderer.render_diff_history_block(&entry.display, &entry.diff);
    let expanded_text: String = expanded
        .priority_line_body_content()
        .expect("expanded background diff body")
        .spans()
        .iter()
        .map(|span| span.text.as_str())
        .collect();
    assert!(expanded_text.starts_with("@@ -1,0 +1,1 @@"));
    assert!(expanded_text.contains(&format!("+{}", "b".repeat(bytes))));
    let tau_proto::ToolUsePayload::Diff(summary) = &renderer.transcript.history.diff_blocks[0].diff
    else {
        panic!("single-file diff after reprojection");
    };
    let tau_proto::DiffLine::Add { text } = &summary.hunks[0].lines[0] else {
        panic!("added line after reprojection");
    };
    assert_eq!(
        text.as_ptr(),
        retained_pointer,
        "hidden/full/expanded reprojection must borrow retained history"
    );
}

/// Cancellation-derived background errors borrow both large DTO fields at
/// dispatch and preserve exact hidden-to-full error/body reprojection.
#[test]
fn large_background_error_borrows_descriptor_and_details() {
    let payload_text = "p".repeat(1024 * 1024);
    let payload_pointer = payload_text.as_ptr();
    let details_text = "d".repeat(2 * 1024 * 1024);
    let details_pointer = details_text.as_ptr();
    let event = tau_proto::Event::ToolBackgroundError(tau_proto::ToolBackgroundError {
        restart_repair: false,
        outcome: Default::default(),
        captured_output: None,
        call_id: "large-background-error".into(),
        tool_name: tau_proto::ToolName::new("edit"),
        tool_type: tau_proto::ToolType::Function,
        message: "cancelled remotely".to_owned(),
        details: Some(tau_proto::CborValue::Text(details_text)),
        display: Some(tau_proto::ToolUseState {
            args: "src/error.rs".to_owned(),
            status: tau_proto::ToolUseStatus::Success,
            status_text: "false-success".to_owned(),
            payload: Some(tau_proto::ToolUsePayload::Text { text: payload_text }),
            ..Default::default()
        }),
        originator: tau_proto::PromptOriginator::User,
    });

    let observed_payload = Rc::new(Cell::new(std::ptr::null()));
    let observed_details = Rc::new(Cell::new(std::ptr::null()));
    let observed_payload_for_hook = Rc::clone(&observed_payload);
    let observed_details_for_hook = Rc::clone(&observed_details);
    super::set_tool_terminal_descriptor_observer_for_test(Some(Box::new(
        move |descriptor, details| {
            let Some(tau_proto::ToolUseState {
                payload: Some(tau_proto::ToolUsePayload::Text { text }),
                ..
            }) = descriptor
            else {
                return;
            };
            let Some(tau_proto::CborValue::Text(details)) = details else {
                return;
            };
            observed_payload_for_hook.set(text.as_ptr());
            observed_details_for_hook.set(details.as_ptr());
        },
    )));

    let mut renderer = renderer_for_agent_id_tests();
    renderer.set_show_tools(path_tau_config_settings::ShowTools::Off);
    assert!(renderer.handle_tool_events(&event, tau_proto::UnixMicros::new(9)));
    super::set_tool_terminal_descriptor_observer_for_test(None);
    assert_eq!(observed_payload.get(), payload_pointer);
    assert_eq!(observed_details.get(), details_pointer);
    assert_eq!(renderer.transcript.history.tool_history.len(), 1);
    let entry = &renderer.transcript.history.tool_history[0];
    assert_eq!(
        rendered_tool_header(&entry.display),
        "edit src/error.rs err: cancelled remotely"
    );
    let Some(tau_proto::ToolUsePayload::Text { text }) = &entry.display.payload else {
        panic!("retained text payload");
    };
    assert_eq!(text.len(), 1024 * 1024);
    assert_ne!(text.as_ptr(), payload_pointer);
    drop(event);

    let replacements = renderer.block_replacement_count_for_test();
    renderer.set_show_tools(path_tau_config_settings::ShowTools::Full);
    assert_eq!(
        renderer.block_replacement_count_for_test(),
        replacements + 1
    );
    let block =
        renderer.render_tool_history_block(&renderer.transcript.history.tool_history[0].display);
    let body: String = block
        .priority_line_body_content()
        .expect("full error text body")
        .spans()
        .iter()
        .map(|span| span.text.as_str())
        .collect();
    assert_eq!(
        body,
        "p".repeat(1024 * 1024),
        "hidden-to-full reprojection publishes the exact retained body"
    );
}

/// Results retain completed operation severity while terminal errors replace
/// contradictory hints; neither may discard unrelated presentation metadata.
#[test]
fn canonical_terminal_outcome_owns_status_matrix() {
    use tau_proto::ToolUseStatus::{Error, InProgress, Success, Warning};

    let cases = [
        (
            Success,
            "custom-success",
            super::TerminalToolOutcome::Result,
            Success,
            "ok",
        ),
        (Error, "7", super::TerminalToolOutcome::Result, Error, "7"),
        (Error, " ", super::TerminalToolOutcome::Result, Error, "err"),
        (
            InProgress,
            "still-running",
            super::TerminalToolOutcome::Result,
            Success,
            "ok",
        ),
        (
            Warning,
            "timeout",
            super::TerminalToolOutcome::Result,
            Warning,
            "timeout",
        ),
        (
            Warning,
            "",
            super::TerminalToolOutcome::Result,
            Warning,
            "warn",
        ),
        (
            Success,
            "false-ok",
            super::TerminalToolOutcome::Error {
                canonical_message: "\n canonical-failure\ntrailing",
            },
            Error,
            "canonical-failure",
        ),
        (
            Warning,
            "false-warning",
            super::TerminalToolOutcome::Error {
                canonical_message: "canonical-failure",
            },
            Error,
            "canonical-failure",
        ),
        (
            InProgress,
            "still-running",
            super::TerminalToolOutcome::Error {
                canonical_message: "canonical-failure",
            },
            Error,
            "canonical-failure",
        ),
        (
            Error,
            "custom-error",
            super::TerminalToolOutcome::Error {
                canonical_message: "canonical-failure",
            },
            Error,
            "custom-error",
        ),
        (
            Error,
            " ",
            super::TerminalToolOutcome::Error {
                canonical_message: "",
            },
            Error,
            "err",
        ),
    ];

    for (descriptor_status, descriptor_text, outcome, expected_status, expected_text) in cases {
        let descriptor = tau_proto::ToolUseState {
            args: "terminal-args".to_owned(),
            info_chips: vec!["metadata-sentinel".to_owned()],
            status: descriptor_status,
            status_text: descriptor_text.to_owned(),
            ..Default::default()
        };
        let normalized = super::normalize_terminal_tool_use_state(descriptor, outcome);

        assert_eq!(normalized.status, expected_status);
        assert_eq!(normalized.status_text, expected_text);
        assert_eq!(normalized.args, "terminal-args");
        assert_eq!(normalized.info_chips, ["metadata-sentinel"]);
    }
}

/// Foreground results retain failed-operation labels, while error events
/// replace stale success hints with the canonical failure wording.
#[test]
fn terminal_builders_render_canonical_status_wording() {
    let result = tau_proto::ToolResultDisplay {
        call_id: "result-call".into(),
        tool_name: tau_proto::ToolName::new("generic"),
        tool_type: tau_proto::ToolType::Function,
        kind: tau_proto::ToolResultKind::Final,
        display: Some(tau_proto::ToolUseState {
            args: "terminal-args".to_owned(),
            blobs: vec![tau_proto::ToolUseBlob {
                key: "0123456789abcdef01234567".parse().expect("input key"),
                filename: Some("input.png".into()),
            }],
            blob_output: Some(tau_proto::ToolUseBlobOutput::Pending),
            status: tau_proto::ToolUseStatus::Error,
            status_text: "7".to_owned(),
            ..Default::default()
        }),
        originator: tau_proto::PromptOriginator::User,
    };
    assert_eq!(
        rendered_tool_header(&super::EventRenderer::tool_result_display(
            &result.tool_name,
            result.display.as_ref(),
            None,
        )),
        "generic terminal-args input.png err: 7"
    );

    let error = tau_proto::ToolError {
        captured_output: None,
        presentation: Default::default(),
        call_id: "error-call".into(),
        tool_name: tau_proto::ToolName::new("generic"),
        tool_type: tau_proto::ToolType::Function,
        message: "canonical-failure".to_owned(),
        details: None,
        display: Some(tau_proto::ToolUseState {
            args: "terminal-args".to_owned(),
            status: tau_proto::ToolUseStatus::Success,
            status_text: "false-ok".to_owned(),
            ..Default::default()
        }),
        originator: tau_proto::PromptOriginator::User,
    };
    assert_eq!(
        rendered_tool_header(&super::EventRenderer::tool_error_display_fields(
            &error.tool_name,
            false,
            &error.message,
            error.details.as_ref(),
            error.display.as_ref(),
        )),
        "generic terminal-args err: canonical-failure"
    );
}

/// Delegate error fallback metadata survives normalization when `agent_start`
/// has no producer descriptor.
#[test]
fn delegate_error_fallback_retains_stats_and_canonical_wording() {
    let error = tau_proto::ToolError {
        captured_output: None,
        presentation: Default::default(),
        call_id: "delegate-error".into(),
        tool_name: tau_proto::ToolName::new("agent_start"),
        tool_type: tau_proto::ToolType::Function,
        message: "canonical-delegate-failure".to_owned(),
        details: Some(tau_proto::CborValue::Text("line one\nline two".to_owned())),
        display: None,
        originator: tau_proto::PromptOriginator::User,
    };

    assert_eq!(
        rendered_tool_header(&super::EventRenderer::tool_error_display_fields(
            &error.tool_name,
            true,
            &error.message,
            error.details.as_ref(),
            error.display.as_ref(),
        )),
        "agent_start 2L, 17B err: canonical-delegate-failure"
    );
}

/// Result rows keep command exit status separate from tool invocation status.
#[test]
fn foreground_result_events_preserve_display_status() {
    use tau_proto::ToolUseStatus::{Error, Success};

    for (tool_name, args, status, label, exit_chip, suffix_text) in [
        (
            "shell_command",
            "exit 7",
            Success,
            "ok",
            Some("exit: 7"),
            "exit: 7 0s ok",
        ),
        (
            "shell_command",
            "kill -TERM $$",
            Error,
            "signal 15",
            None,
            "0s err: signal 15",
        ),
        (
            "shell_command",
            "sleep 2",
            Error,
            "timeout",
            None,
            "0s err: timeout",
        ),
        // WaitTracker keeps source severity, but replaces the source arguments
        // with its tool name and removes source stats/payload.
        ("wait", "shell", Error, "timeout", None, "0s err: timeout"),
    ] {
        let mut renderer = renderer_for_agent_id_tests();
        let agent = agent_id("foreground-agent");
        renderer.switch_agent(agent.clone());
        renderer.handle(&tau_proto::Event::ToolStarted(tau_proto::ToolStarted {
            model_visible_name: None,
            parent_call_id: None,
            invocation_policy: tau_proto::ToolInvocationPolicy::default(),
            call_id: "foreground-result".into(),
            tool_name: tau_proto::ToolName::new(tool_name),
            arguments: tau_proto::CborValue::Map(Vec::new()),
            agent_id: agent,
            originator: tau_proto::PromptOriginator::User,
        }));
        renderer.handle(&tau_proto::Event::ToolResultDisplay(
            tau_proto::ToolResultDisplay {
                call_id: "foreground-result".into(),
                tool_name: tau_proto::ToolName::new(tool_name),
                tool_type: tau_proto::ToolType::Function,
                kind: tau_proto::ToolResultKind::Final,
                display: Some(tau_proto::ToolUseState {
                    args: args.to_owned(),
                    status,
                    info_chips: exit_chip.into_iter().map(str::to_owned).collect(),
                    status_text: label.to_owned(),
                    ..Default::default()
                }),
                originator: tau_proto::PromptOriginator::User,
            },
        ));

        assert!(renderer.transcript.runtime.tool_calls.is_empty());
        assert_eq!(renderer.transcript.history.tool_history.len(), 1);
        let display = &renderer.transcript.history.tool_history[0].display;
        assert_eq!(
            rendered_tool_header(display),
            format!("{tool_name} {args} {suffix_text}")
        );
        let expected_status = if status == Error {
            ToolStatus::Error
        } else {
            ToolStatus::Success
        };
        assert!(
            display
                .suffixes
                .iter()
                .any(|suffix| suffix.status == expected_status)
        );
        if let Some(chip) = exit_chip {
            assert!(
                display
                    .suffixes
                    .iter()
                    .any(|suffix| { suffix.text == chip && suffix.status == ToolStatus::Info })
            );
        }
    }
}

/// Background results preserve failed-operation labels and error events replace
/// stale success hints, through the same normalization as foreground results.
#[test]
fn background_terminal_handlers_normalize_status() {
    let mut renderer = renderer_for_agent_id_tests();
    for call_id in ["background-result", "background-error"] {
        renderer.handle_socket_delivery(
            &tau_proto::Event::ToolStarted(tau_proto::ToolStarted {
                model_visible_name: None,
                parent_call_id: None,
                invocation_policy: tau_proto::ToolInvocationPolicy::default(),
                call_id: call_id.into(),
                tool_name: tau_proto::ToolName::new("generic"),
                arguments: tau_proto::CborValue::Map(Vec::new()),
                agent_id: agent_id("background-agent"),
                originator: tau_proto::PromptOriginator::User,
            }),
            tau_proto::UnixMicros::new(1),
            RendererDeliveryId::new(1),
        );
        renderer.handle_socket_delivery(
            &tau_proto::Event::ToolResultDisplay(tau_proto::ToolResultDisplay {
                call_id: call_id.into(),
                tool_name: tau_proto::ToolName::new("generic"),
                tool_type: tau_proto::ToolType::Function,
                kind: tau_proto::ToolResultKind::BackgroundPlaceholder,
                display: None,
                originator: tau_proto::PromptOriginator::User,
            }),
            tau_proto::UnixMicros::new(2),
            RendererDeliveryId::new(2),
        );
    }

    renderer.handle_socket_delivery(
        &tau_proto::Event::ToolBackgroundResultDisplay(tau_proto::ToolBackgroundResultDisplay {
            call_id: "background-result".into(),
            tool_name: tau_proto::ToolName::new("generic"),
            tool_type: tau_proto::ToolType::Function,
            display: Some(tau_proto::ToolUseState {
                args: "result-metadata".to_owned(),
                status: tau_proto::ToolUseStatus::Error,
                status_text: "signal 15".to_owned(),
                ..Default::default()
            }),
            originator: tau_proto::PromptOriginator::User,
        }),
        tau_proto::UnixMicros::new(3),
        RendererDeliveryId::new(3),
    );
    renderer.handle_socket_delivery(
        &tau_proto::Event::ToolBackgroundError(tau_proto::ToolBackgroundError {
            restart_repair: false,
            outcome: Default::default(),
            captured_output: None,
            call_id: "background-error".into(),
            tool_name: tau_proto::ToolName::new("generic"),
            tool_type: tau_proto::ToolType::Function,
            message: "background-failure".to_owned(),
            details: None,
            display: Some(tau_proto::ToolUseState {
                args: "error-metadata".to_owned(),
                status: tau_proto::ToolUseStatus::Success,
                status_text: "false-ok".to_owned(),
                ..Default::default()
            }),
            originator: tau_proto::PromptOriginator::User,
        }),
        tau_proto::UnixMicros::new(4),
        RendererDeliveryId::new(4),
    );

    let headers = renderer
        .transcript
        .history
        .tool_history
        .iter()
        .map(|entry| rendered_tool_header(&entry.display))
        .collect::<Vec<_>>();
    assert_eq!(headers[0], "generic result-metadata 0s err: signal 15");
    assert_eq!(
        headers[1],
        "generic error-metadata 0s err: background-failure"
    );
    assert!(renderer.transcript.runtime.tool_calls.is_empty());
}

/// Generic tool events must keep protocol IDs in the transcript lifecycle and
/// background guard while an equal shell-domain string remains independent.
#[test]
fn transcript_tool_runtime_retains_typed_ids_across_background_and_terminal_events() {
    let agent = agent_id("runtime-agent");
    let call_id = tau_proto::ToolCallId::from("shared-runtime-id");
    let shell_id = tau_proto::ShellCommandId::parse(call_id.as_str()).expect("valid shell id");
    let session_id = tau_proto::SessionId::parse("runtime-session").expect("valid session id");
    let mut renderer = renderer_for_agent_id_tests();
    renderer.switch_agent(agent.clone());

    renderer.handle(&tau_proto::Event::UiShellCommand(
        tau_proto::UiShellCommand {
            session_id,
            command_id: shell_id.clone(),
            command: "printf independent".to_owned(),
            include_in_context: true,
            target_agent_id: Some(agent.clone()),
        },
    ));
    renderer.handle(&tau_proto::Event::ToolStarted(tau_proto::ToolStarted {
        model_visible_name: None,
        parent_call_id: None,
        invocation_policy: tau_proto::ToolInvocationPolicy::default(),
        call_id: call_id.clone(),
        tool_name: tau_proto::ToolName::new("extension_custom"),
        arguments: tau_proto::CborValue::Text("custom input".to_owned()),
        agent_id: agent,
        originator: tau_proto::PromptOriginator::User,
    }));
    renderer.handle(&tau_proto::Event::ToolProgress(tau_proto::ToolProgress {
        call_id: call_id.clone(),
        tool_name: tau_proto::ToolName::new("extension_custom"),
        message: Some("running".to_owned()),
        progress: None,
        display: None,
    }));

    let typed_calls: &HashMap<tau_proto::ToolCallId, super::ToolCallState> =
        &renderer.transcript.runtime.tool_calls;
    let live_block = typed_calls[&call_id].block_id.expect("live tool row");
    let typed_shell_blocks: &HashMap<tau_proto::ShellCommandId, super::ShellBlockState> =
        &renderer.transcript.runtime.shell_blocks;
    assert!(typed_shell_blocks.contains_key(&shell_id));

    renderer.handle(&tau_proto::Event::ToolResultDisplay(
        tau_proto::ToolResultDisplay {
            call_id: call_id.clone(),
            tool_name: tau_proto::ToolName::new("extension_custom"),
            tool_type: tau_proto::ToolType::Custom,
            kind: tau_proto::ToolResultKind::BackgroundPlaceholder,
            display: None,
            originator: tau_proto::PromptOriginator::User,
        },
    ));
    let typed_backgrounds: &HashSet<tau_proto::ToolCallId> =
        &renderer.transcript.status.main_backgrounded_tools;
    assert!(typed_backgrounds.contains(&call_id));

    for size in ["1 MiB", "2 MiB"] {
        renderer.handle(&tau_proto::Event::ToolProgress(tau_proto::ToolProgress {
            call_id: call_id.clone(),
            tool_name: tau_proto::ToolName::new("extension_custom"),
            display: Some(tau_proto::ToolUseState {
                args: "https://example.test/image".to_owned(),
                info_chips: vec![size.to_owned()],
                ..Default::default()
            }),
            message: None,
            progress: None,
        }));
        let state = &renderer.transcript.runtime.tool_calls[&call_id];
        assert_eq!(state.block_id, Some(live_block));
        let header = rendered_tool_header(state.live_display.as_ref().expect("progress row"));
        assert!(header.contains("https://example.test/image"));
        assert!(header.contains(size));
        assert!(!header.contains("custom input"));
    }

    let terminal = tau_proto::Event::ToolBackgroundError(tau_proto::ToolBackgroundError {
        restart_repair: false,
        outcome: Default::default(),
        captured_output: None,
        call_id: call_id.clone(),
        tool_name: tau_proto::ToolName::new("extension_custom"),
        tool_type: tau_proto::ToolType::Custom,
        message: "cancelled remotely".to_owned(),
        details: None,
        display: None,
        originator: tau_proto::PromptOriginator::User,
    });
    renderer.handle(&terminal);
    let settled_history_len = renderer.transcript.history.tool_history.len();
    renderer.handle(&terminal);

    assert!(
        !renderer
            .transcript
            .runtime
            .tool_calls
            .contains_key(&call_id)
    );
    assert!(
        !renderer
            .transcript
            .status
            .main_backgrounded_tools
            .contains(&call_id)
    );
    assert!(
        renderer
            .transcript
            .runtime
            .shell_blocks
            .contains_key(&shell_id)
    );
    assert_eq!(
        renderer.transcript.history.tool_history.len(),
        settled_history_len + 1,
        "a duplicate late terminal keeps the existing unknown-terminal fallback"
    );
}

/// Blocker action labels stay visible from the live start through each terminal
/// lifecycle, without exposing other structured invocation or terminal fields.
#[test]
fn blocker_actions_survive_live_and_terminal_tool_lifecycles() {
    for tool_name in ["task_blocker", "work_task_blocker"] {
        let mut renderer = renderer_for_agent_id_tests();

        let add = blocker_started(tool_name, "blocker-add", "add");
        renderer.handle_socket_delivery(
            &tau_proto::Event::ToolStarted(add),
            tau_proto::UnixMicros::new(1),
            RendererDeliveryId::new(1),
        );
        assert_eq!(
            rendered_tool_header(
                renderer.transcript.runtime.tool_calls["blocker-add"]
                    .live_display
                    .as_ref()
                    .expect("live blocker display"),
            ),
            format!("{tool_name} add 0s pending")
        );
        renderer.handle_socket_delivery(
            &tau_proto::Event::ToolProgress(tau_proto::ToolProgress {
                call_id: "blocker-add".into(),
                tool_name: tau_proto::ToolName::new(tool_name),
                message: Some("private progress message".to_owned()),
                progress: None,
                display: Some(tau_proto::ToolUseState {
                    args: "private progress descriptor".to_owned(),
                    mode: "private mode".to_owned(),
                    info_chips: vec!["private progress chip".to_owned()],
                    payload: Some(tau_proto::ToolUsePayload::Text {
                        text: "private progress payload".to_owned(),
                    }),
                    ..Default::default()
                }),
            }),
            tau_proto::UnixMicros::new(2),
            RendererDeliveryId::new(2),
        );
        let progress_header = rendered_tool_header(
            renderer.transcript.runtime.tool_calls["blocker-add"]
                .live_display
                .as_ref()
                .expect("progress blocker display"),
        );
        assert!(progress_header.starts_with(&format!("{tool_name} add ")));
        assert!(progress_header.ends_with(" pending"));
        assert!(!progress_header.contains("private"));
        assert!(
            !rendered_tool_block_text(
                renderer.transcript.runtime.tool_calls["blocker-add"]
                    .live_display
                    .as_ref()
                    .expect("progress blocker display"),
            )
            .contains("private")
        );
        renderer.handle_socket_delivery(
            &tau_proto::Event::ToolError(blocker_error(tool_name, "blocker-add")),
            tau_proto::UnixMicros::new(3),
            RendererDeliveryId::new(3),
        );

        let cancel = blocker_started(tool_name, "blocker-cancel", "cancel");
        renderer.handle_socket_delivery(
            &tau_proto::Event::ToolStarted(cancel),
            tau_proto::UnixMicros::new(4),
            RendererDeliveryId::new(4),
        );
        renderer.handle_socket_delivery(
            &tau_proto::Event::ToolCancelled(tau_proto::ToolCancelled {
                output: None,
                captured_output: None,
                presentation: Default::default(),
                call_id: "blocker-cancel".into(),
                tool_name: tau_proto::ToolName::new(tool_name),
                tool_type: tau_proto::ToolType::Function,
                display: Some(tau_proto::ToolUseState {
                    blobs: vec![tau_proto::ToolUseBlob {
                        key: "0123456789abcdef01234567".parse().expect("input key"),
                        filename: Some("private input".into()),
                    }],
                    blob_output: Some(tau_proto::ToolUseBlobOutput::Ready(
                        tau_proto::ToolUseBlob {
                            key: "aabbccddeeff001122334455".parse().expect("output key"),
                            filename: Some("private output".into()),
                        },
                    )),
                    ..Default::default()
                }),
            }),
            tau_proto::UnixMicros::new(5),
            RendererDeliveryId::new(5),
        );

        let list = blocker_started(tool_name, "blocker-list", "list");
        renderer.handle_socket_delivery(
            &tau_proto::Event::ToolStarted(list),
            tau_proto::UnixMicros::new(6),
            RendererDeliveryId::new(6),
        );
        renderer.handle_socket_delivery(
            &tau_proto::Event::ToolResultDisplay(blocker_result(tool_name, "blocker-list")),
            tau_proto::UnixMicros::new(7),
            RendererDeliveryId::new(7),
        );

        let headers = renderer
            .transcript
            .history
            .tool_history
            .iter()
            .map(|entry| rendered_tool_header(&entry.display))
            .collect::<Vec<_>>();
        assert!(headers[0].starts_with(&format!("{tool_name} add 0s err: failed")));
        assert!(headers[1].starts_with(&format!("{tool_name} cancel 0s cancelled")));
        assert_eq!(headers[2], format!("{tool_name} list 0s ok"));
        assert!(
            renderer
                .transcript
                .history
                .tool_history
                .iter()
                .all(|entry| !rendered_tool_block_text(&entry.display).contains("private"))
        );
    }
}

/// Compact live projection must reuse the verbose header formatter with a
/// controlled nonzero elapsed duration while removing only the payload body.
#[test]
fn compact_live_tool_projection_matches_verbose_header_with_elapsed_state() {
    let mut renderer = renderer_for_agent_id_tests();
    let mut display = render_tool_use_state(
        "wait",
        &tau_proto::ToolUseState {
            args: "60m".to_owned(),
            status: tau_proto::ToolUseStatus::InProgress,
            status_text: tau_proto::PROGRESS_INDICATOR_TEXT.to_owned(),
            payload: Some(tau_proto::ToolUsePayload::Text {
                text: "private wait payload".to_owned(),
            }),
            ..Default::default()
        },
    );
    EventRenderer::upsert_tool_duration_suffix(&mut display, Duration::from_secs(337), None);

    let verbose = renderer.render_live_tool_block(&display);
    renderer.presentation.verbose_mode = false;
    let compact = renderer.render_live_tool_block(&display);
    let header = |block: &tau_cli_term::StyledBlock| {
        block
            .priority_line_content()
            .expect("tool priority header")
            .layout(120)
            .iter()
            .map(|cell| cell.ch)
            .collect::<String>()
            .trim_end()
            .to_owned()
    };

    assert_eq!(header(&verbose), header(&compact));
    assert_eq!(header(&compact), "wait 60m 337s …");
}

/// An invalid blocker action fails closed through terminal rendering rather
/// than letting untrusted progress or result descriptors reach the compact
/// header.
#[test]
fn malformed_blocker_action_hides_all_descriptor_payloads() {
    for tool_name in ["task_blocker", "work_task_blocker"] {
        let mut renderer = renderer_for_agent_id_tests();
        let started = blocker_started(tool_name, "malformed-blocker", "delete");
        renderer.handle_socket_delivery(
            &tau_proto::Event::ToolStarted(started),
            tau_proto::UnixMicros::new(1),
            RendererDeliveryId::new(1),
        );
        renderer.handle_socket_delivery(
            &tau_proto::Event::ToolResultDisplay(blocker_result(tool_name, "malformed-blocker")),
            tau_proto::UnixMicros::new(2),
            RendererDeliveryId::new(2),
        );
        let header = rendered_tool_header(
            &renderer
                .transcript
                .history
                .tool_history
                .last()
                .expect("completed malformed blocker")
                .display,
        );
        assert_eq!(header, format!("{tool_name} 0s ok"));
        assert!(!header.contains("private"));
        assert!(!header.contains("unrelated"));
    }
}

/// Missing, non-text, duplicate, and container action values must all fail
/// closed rather than selecting one potentially valid-looking map entry.
#[test]
fn blocker_action_descriptor_rejects_ambiguous_or_invalid_arguments() {
    let invalid_arguments = [
        tau_proto::CborValue::Map(vec![]),
        tau_proto::CborValue::Map(vec![(
            tau_proto::CborValue::Text("action".to_owned()),
            tau_proto::CborValue::Integer(1.into()),
        )]),
        tau_proto::CborValue::Map(vec![
            (
                tau_proto::CborValue::Text("action".to_owned()),
                tau_proto::CborValue::Text("add".to_owned()),
            ),
            (
                tau_proto::CborValue::Text("action".to_owned()),
                tau_proto::CborValue::Text("list".to_owned()),
            ),
        ]),
        tau_proto::CborValue::Array(vec![tau_proto::CborValue::Text("add".to_owned())]),
    ];

    for tool_name in ["task_blocker", "work_task_blocker"] {
        for arguments in &invalid_arguments {
            let mut started = blocker_started(tool_name, "invalid-action", "add");
            started.arguments = arguments.clone();
            assert!(super::blocker_action_descriptor(&started).is_none());
        }
    }
}

/// Prefix recognition includes only the new structural name, never the removed
/// exact legacy alias or unrelated lookalikes.
#[test]
fn blocker_name_recognition_excludes_legacy_aliases() {
    for name in ["task_blocker", "work_task_blocker"] {
        assert!(super::is_blocker_tool_name(name));
    }
    for name in ["blocker", "_task_blocker", "task_blocker_extra"] {
        assert!(!super::is_blocker_tool_name(name));
    }
}

/// Cold attachment reconstructs a pending blocker start before its replayed
/// terminal, so the safe action label remains available after completion.
#[test]
fn reconstructed_blocker_start_preserves_action_for_replayed_completion() {
    for tool_name in ["task_blocker", "work_task_blocker"] {
        let mut renderer = renderer_for_agent_id_tests();
        let started = blocker_started(tool_name, "replayed-blocker", "list");
        let owner = started.agent_id.clone();
        let event = tau_proto::Event::ToolStarted(started);

        renderer.handle_reconstructed_tool_start_socket_delivery(
            &event,
            &owner,
            tau_proto::UnixMicros::new(10),
            RendererDeliveryId::new(10),
        );
        renderer.handle_socket_delivery(
            &tau_proto::Event::ToolResultDisplay(blocker_result(tool_name, "replayed-blocker")),
            tau_proto::UnixMicros::new(11),
            RendererDeliveryId::new(11),
        );

        assert_eq!(
            renderer
                .transcript
                .history
                .tool_history
                .last()
                .expect("completed replayed blocker")
                .display
                .args,
            "list"
        );
    }
}

/// Queued-prompt layout receives fixed-size source windows even for arbitrarily
/// large ASCII and zero-width Unicode input.
#[test]
fn queued_prompt_source_windows_are_bounded() {
    let ascii = "a".repeat(1024 * 1024);
    let combining = "\u{301}".repeat(1024 * 1024);

    for source in [&ascii, &combining] {
        assert!(bounded_queued_line_start(source).len() <= QUEUED_PROJECTION_WINDOW_BYTES);
        assert!(bounded_queued_line_end(source).len() <= QUEUED_PROJECTION_WINDOW_BYTES);
    }
}

/// The production projection builder must not retain a complete huge prompt or
/// expand any rendered component beyond its fixed source windows.
#[test]
fn queued_prompt_projection_drops_huge_unabridged_content() {
    let source = format!("{}\n{}", "a".repeat(1024 * 1024), "界".repeat(1024 * 1024));
    let projection =
        queued_prompt_projection(&crate::tests::cli_test_theme(), false, "○ ".into(), &source);

    assert!(projection.unabridged.is_none());
    for excerpt in [&projection.first, &projection.last] {
        let retained: usize = excerpt.spans().iter().map(|span| span.text.len()).sum();
        assert!(retained <= QUEUED_PROJECTION_WINDOW_BYTES);
    }
}

/// Tail excerpts preserve the Markdown context of bounded prompts and do not
/// guess the context of a tail separated from its opening source lines.
#[test]
fn queued_prompt_excerpts_keep_contextual_links() {
    let theme = crate::tests::cli_test_theme();
    let url = "https://example.test/";
    let link = format!("[label]({url})");
    let excerpt = |text| queued_prompt_projection(&theme, true, "○ ".into(), text).last;
    let fenced = format!("~~~text\ninside a fence\n{link}");
    let oversized = format!(
        "~~~text\n{}\n{link}",
        "界".repeat(QUEUED_PROJECTION_WINDOW_BYTES)
    );
    for source in [&fenced, &oversized] {
        let last = excerpt(source);
        let literal = last
            .spans()
            .iter()
            .map(|span| span.text.as_str())
            .collect::<String>();
        assert_eq!(literal, link);
        assert!(last.spans().iter().all(|span| span.hyperlink.is_none()));
    }
    let ordinary = format!("normal prose\nsecond line\n{link}");
    let last = excerpt(&ordinary);
    assert_eq!(last.spans()[0].text, "label");
    assert_eq!(last.spans()[0].hyperlink.as_deref(), Some(url));

    let table = format!("| {link} | Heading |\n| --- | --- |\n| Body | {link} |");
    let table = queued_prompt_projection(&theme, true, "○ ".into(), &table);
    for line in [table.first, table.last] {
        let links = line
            .spans()
            .iter()
            .filter_map(|span| {
                span.hyperlink
                    .as_deref()
                    .map(|url| (span.text.as_str(), url))
            })
            .collect::<Vec<_>>();
        assert_eq!(links, [("label", url)]);
        assert!(line.spans().iter().all(|span| span.table.is_none()));
    }
}

/// Queued prompt text and the synthetic queue-state annotation must retain
/// independent semantic styles in both verbose and compact projections.
#[test]
fn queued_prompt_projection_styles_synthetic_annotations_separately() {
    use tau_cli_term::Color;

    let theme = tau_themes::Theme::parse(
        r#"{
            styles: {
                "user.prompt.queued": { fg: "white" },
                "queued.indicator": { fg: "yellow" },
            }
        }"#,
    )
    .expect("valid queued-prompt theme");
    let projection = queued_prompt_projection(&theme, false, "○ ".into(), "Some prompt");
    let unabridged = projection
        .unabridged
        .as_ref()
        .expect("short queued prompt has an unabridged projection");

    assert_eq!(unabridged.spans().len(), 2);
    assert_eq!(unabridged.spans()[0].text, "Some prompt");
    assert_eq!(unabridged.spans()[0].style.fg, Some(Color::White));
    assert_eq!(unabridged.spans()[1].text, " (queued)");
    assert_eq!(unabridged.spans()[1].style.fg, Some(Color::Yellow));

    for label in &projection.labels {
        assert_eq!(label.spans().len(), 1);
        assert_eq!(label.spans()[0].style.fg, Some(Color::Yellow));
    }
}

/// Every bottom-status element must keep the ten-point band documented by
/// `ARCH-tau-cli`, including shared operational and optional debug bands.
#[test]
fn status_element_priorities_cover_every_element() {
    use super::StatusElement;

    let priorities = [
        (StatusElement::Identity, 0),
        (StatusElement::Context, 10),
        (StatusElement::Tools, 20),
        (StatusElement::ActiveAgents, 20),
        (StatusElement::Description, 30),
        (StatusElement::WorkTitle, 30),
        (StatusElement::ModelAdjustment, 30),
        (StatusElement::Watchers, 40),
        (StatusElement::WeeklyQuota, 50),
        (StatusElement::UiIoDebug, 60),
        (StatusElement::RedrawDebug, 70),
    ];

    for (element, expected) in priorities {
        assert_eq!(element.priority().get(), expected, "{element:?}");
    }
}

/// Generic complete stats keep a watched row running across an inner
/// continuation until the outer turn becomes idle.
#[test]
fn watched_agent_stats_keep_running_until_outer_turn_is_idle() {
    let mut renderer = renderer_for_agent_id_tests();
    renderer.handle(&tau_proto::Event::AgentWatchesUpdated(
        tau_proto::AgentWatchesUpdated {
            session_id: "s1"
                .parse::<tau_proto::SessionId>()
                .expect("known-safe SessionId must be valid"),
            watcher_id: agent_id("manager"),
            watched_agent_ids: vec![agent_id("worker")],
            changed_agent_id: Some(agent_id("worker")),
            cause: tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
        },
    ));
    let stats = |runtime_state| {
        tau_proto::Event::AgentStatsUpdated(tau_proto::AgentStatsUpdated {
            session_id: "s1"
                .parse::<tau_proto::SessionId>()
                .expect("known-safe SessionId must be valid"),
            agent_id: agent_id("worker"),
            work_status: Default::default(),
            navigation_mode: tau_proto::AgentNavigationMode::Active,
            runtime_state,
            turn_activity: tau_proto::AgentTurnActivity::Idle,
            tools: Default::default(),
            context: Default::default(),
            inner_turns_total: None,
            queued_context_items: None,
            estimated_api_cost: Default::default(),
            creator_subtree_estimated_api_cost: Default::default(),
        })
    };

    renderer.handle(&stats(tau_proto::AgentRuntimeState::Running));
    assert!(renderer.watched_agent_is_running(&agent_id("worker")));

    renderer.handle(&stats(tau_proto::AgentRuntimeState::Idle));
    assert!(!renderer.watched_agent_is_running(&agent_id("worker")));
}

/// All status phases and missing snapshots must follow the same idle/running
/// row rule without changing topology or counting idle rows as active.
#[test]
fn watched_agent_visibility_status_matrix() {
    use tau_proto::AgentWorkStatusPhase as Phase;
    for phase in [
        None,
        Some(Phase::Unreported),
        Some(Phase::Done),
        Some(Phase::Working),
        Some(Phase::Waiting),
        Some(Phase::Blocked),
        Some(Phase::Unknown),
    ] {
        let mut renderer = renderer_for_agent_id_tests();
        let worker = agent_id("worker");
        let manager = agent_id("manager");
        renderer.selection.current_agent_id = Some(manager.clone());
        renderer
            .watches
            .watched_agents
            .insert(manager.clone(), vec![worker.clone()]);
        renderer
            .watches
            .agent_watchers
            .insert(worker.clone(), vec![manager.clone()]);
        if let Some(phase) = phase {
            renderer.watches.watched_agent_work_statuses.insert(
                worker.clone(),
                tau_proto::AgentWatchWorkStatusNotification {
                    session_id: tau_proto::SessionId::parse("s1").expect("valid session ID"),
                    subscription_id: "watch-1".to_owned(),
                    status_epoch: tau_proto::AgentWorkStatusEpoch::from_raw(1),
                    work_status: tau_proto::WorkStatusSnapshot::new(
                        phase,
                        (phase != Phase::Unreported).then(|| "Task".to_owned()),
                    )
                    .expect("canonical status"),
                    initial: true,
                },
            );
        }
        let idle_visible = matches!(
            phase,
            Some(Phase::Working | Phase::Waiting | Phase::Blocked | Phase::Unknown)
        );
        renderer.refresh_watched_agent_blocks();
        assert_eq!(renderer.watched_agent_is_visible(&worker), idle_visible);
        assert_eq!(
            renderer
                .transcript
                .runtime
                .watched_agent_blocks
                .contains_key(&worker),
            idle_visible
        );
        assert_eq!(renderer.active_side_agent_count(), 0);
        let prompt = tau_proto::AgentPromptId::parse("worker-prompt").expect("valid prompt ID");
        renderer.mark_agent_prompt_active(&worker, &prompt);
        assert!(renderer.watched_agent_is_visible(&worker));
        assert!(
            renderer
                .transcript
                .runtime
                .watched_agent_blocks
                .contains_key(&worker)
        );
        assert_eq!(renderer.active_side_agent_count(), 1);
        renderer.mark_agent_prompt_inactive(&prompt);
        assert_eq!(
            renderer
                .transcript
                .runtime
                .watched_agent_blocks
                .contains_key(&worker),
            idle_visible
        );
        assert_eq!(renderer.active_side_agent_count(), 0);
        assert_eq!(renderer.watches.watched_agents[&manager], vec![worker]);
    }
}

/// Catch-up ordering must converge on Done and Unreported row membership,
/// retain the watch edge, and use prompt activity only until complete stats
/// arrive.
#[test]
fn done_watched_agent_visibility_converges_with_runtime_catch_up() {
    for phase in [
        tau_proto::AgentWorkStatusPhase::Done,
        tau_proto::AgentWorkStatusPhase::Unreported,
    ] {
        let worker = agent_id("worker");
        let manager = agent_id("manager");
        let session = tau_proto::SessionId::parse("s1").expect("valid session ID");
        let watch = tau_proto::Event::AgentWatchesUpdated(tau_proto::AgentWatchesUpdated {
            session_id: session.clone(),
            watcher_id: manager.clone(),
            watched_agent_ids: vec![worker.clone()],
            changed_agent_id: Some(worker.clone()),
            cause: tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
        });
        let done = tau_proto::Event::AgentMessageReceived(tau_proto::AgentMessageReceived {
            delivery_delay: None,
            peer_address: None,
            intended_recipient: None,
            route_request: None,
            peer_review: None,
            message_id: tau_proto::AgentMessageId::parse("done-status").expect("valid message ID"),
            sender_id: worker.clone(),
            sender_session_id: None,
            cli_origin: None,
            recipient_id: manager.clone(),
            kind: tau_proto::AgentMessageKind::WatchWorkStatus,
            watch_provider_status: None,
            watch_work_status: Some(tau_proto::AgentWatchWorkStatusNotification {
                session_id: session.clone(),
                subscription_id: "watch-1".to_owned(),
                status_epoch: tau_proto::AgentWorkStatusEpoch::from_raw(1),
                work_status: tau_proto::WorkStatusSnapshot::new(
                    phase,
                    (phase == tau_proto::AgentWorkStatusPhase::Done)
                        .then(|| "Finished review".to_owned()),
                )
                .expect("canonical status"),
                initial: true,
            }),
            watch_long_wait: None,
            watch_lifecycle: None,
            sender_notice: None,
            recipient_notice: None,
            message: String::new().into(),
        });
        let stats = |runtime_state| {
            tau_proto::Event::AgentStatsUpdated(tau_proto::AgentStatsUpdated {
                session_id: session.clone(),
                agent_id: worker.clone(),
                work_status: Default::default(),
                navigation_mode: tau_proto::AgentNavigationMode::ActiveAuto,
                runtime_state,
                turn_activity: tau_proto::AgentTurnActivity::Idle,
                tools: Default::default(),
                context: Default::default(),
                inner_turns_total: None,
                queued_context_items: None,
                estimated_api_cost: Default::default(),
                creator_subtree_estimated_api_cost: Default::default(),
            })
        };
        let running = stats(tau_proto::AgentRuntimeState::Running);
        for events in [
            [&watch, &done, &running],
            [&running, &watch, &done],
            [&done, &running, &watch],
        ] {
            let mut renderer = renderer_for_agent_id_tests();
            renderer.session.current_session_id = Some(session.clone());
            renderer.selection.current_agent_id = Some(manager.clone());
            for event in events {
                renderer.handle(event);
            }
            assert!(renderer.watched_agent_is_visible(&worker));
            assert!(
                renderer
                    .transcript
                    .runtime
                    .watched_agent_blocks
                    .contains_key(&worker)
            );
            assert_eq!(renderer.active_side_agent_count(), 1);
            renderer.handle(&stats(tau_proto::AgentRuntimeState::Idle));
            assert!(!renderer.watched_agent_is_visible(&worker));
            assert!(
                !renderer
                    .transcript
                    .runtime
                    .watched_agent_blocks
                    .contains_key(&worker)
            );
            assert_eq!(renderer.active_side_agent_count(), 0);
            assert_eq!(
                renderer.watches.watched_agents[&manager],
                vec![worker.clone()]
            );
        }

        let mut renderer = renderer_for_agent_id_tests();
        renderer.session.current_session_id = Some(session.clone());
        renderer.selection.current_agent_id = Some(manager);
        renderer.handle(&watch);
        renderer.handle(&done);
        let prompt = tau_proto::AgentPromptId::parse("worker-prompt").expect("valid prompt ID");
        renderer.mark_agent_prompt_active(&worker, &prompt);
        assert!(
            renderer
                .transcript
                .runtime
                .watched_agent_blocks
                .contains_key(&worker)
        );
        assert_eq!(renderer.active_side_agent_count(), 1);
        renderer.mark_agent_prompt_inactive(&prompt);
        assert!(
            !renderer
                .transcript
                .runtime
                .watched_agent_blocks
                .contains_key(&worker)
        );
        assert_eq!(renderer.active_side_agent_count(), 0);
        renderer.mark_agent_prompt_active(
            &worker,
            &tau_proto::AgentPromptId::parse("next-prompt").expect("valid prompt ID"),
        );
        renderer.handle(&stats(tau_proto::AgentRuntimeState::Idle));
        assert!(!renderer.watched_agent_is_visible(&worker));
        assert_eq!(renderer.active_side_agent_count(), 0);
    }
}

/// The global side-agent count must include intermediate watched ancestors in a
/// recursive chain while retaining unique target counting.
#[test]
fn watched_agent_count_projects_recursive_activity() {
    let mut renderer = renderer_for_agent_id_tests();
    renderer.watches.watched_agents = HashMap::from([
        (agent_id("manager"), vec![agent_id("reviewer")]),
        (agent_id("reviewer"), vec![agent_id("worker")]),
    ]);
    renderer.watches.agent_watchers = HashMap::from([
        (agent_id("reviewer"), vec![agent_id("manager")]),
        (agent_id("worker"), vec![agent_id("reviewer")]),
    ]);
    renderer.watches.active_agent_prompts.insert(
        agent_id("worker"),
        HashSet::from([tau_proto::AgentPromptId::parse("prompt").expect("valid prompt id")]),
    );

    assert_eq!(renderer.active_side_agent_count(), 2);
    renderer.selection.current_agent_id = Some(agent_id("reviewer"));
    assert_eq!(
        renderer.active_side_agent_count(),
        1,
        "the existing selected-agent exclusion remains in force"
    );
}
/// Renderer-owned auto-selection from the empty screen must retarget any
/// pending prompt draft, because the input loop is not involved in remote-event
/// selection changes. Retargeting must not expose a protected draft.
#[test]
fn renderer_auto_select_retargets_pending_prompt_draft() {
    let (_term, handle, _input) = Term::new_virtual(
        80,
        24,
        "> ",
        Box::new(std::io::sink()),
        tau_cli_term::CursorShape::Bar,
    );
    handle.set_sensitive_prompt_policy(crate::chat::redact_sensitive_draft);
    handle.set_buffer(":gccp connect PRIVATE_DRAFT".to_owned(), 0);
    let initial_draft = handle.draft_snapshot();
    handle.set_buffer("PRIVATE_DRAFT".to_owned(), 0);
    let mut renderer = super::EventRenderer::new(
        handle,
        tau_cli_term::CompletionData::new(),
        crate::tests::cli_test_theme(),
    );
    let draft_handle = path_std_sync::Arc::new((
        path_std_sync::Mutex::new(DraftSlot {
            send_content: true,
            ..Default::default()
        }),
        path_std_sync::Condvar::new(),
    ));
    let session_id = path_std_sync::Arc::new(path_std_sync::Mutex::new(
        tau_proto::SessionId::parse("s1").expect("session id"),
    ));
    renderer.set_draft_retargeter(draft_handle.clone(), session_id);
    queue_prompt_draft_snapshot(
        draft_handle.as_ref(),
        "s1".parse::<tau_proto::SessionId>()
            .expect("known-safe SessionId must be valid"),
        None,
        initial_draft,
    );

    renderer.handle_recorded_at(
        &tau_proto::Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
            internal_content: None,
            delayed: false,
            inference_activation: false,
            agent_id: agent_id("agent-a"),
            text: "submitted".to_owned(),
            trusted_internal_spans: Vec::new(),
            message_class: tau_proto::PromptMessageClass::User,
            internal_kind: None,
            originator: tau_proto::PromptOriginator::User,
            submission_source: tau_proto::PromptSubmissionSource::HumanUi,
            display_name: None,
            ctx_id: None,
        }),
        tau_proto::UnixMicros::now(),
    );

    let (mtx, _cv) = draft_handle.as_ref();
    let slot = mtx.lock().expect("draft slot");
    let (epoch, draft) = slot.pending.as_ref().expect("retargeted draft");
    assert_eq!(*epoch, 1);
    assert_eq!(
        draft.session_id,
        tau_proto::SessionId::parse("s1").expect("known-safe SessionId must be valid")
    );
    assert_eq!(draft.target_agent_id, Some(agent_id("agent-a")));
    assert_eq!(draft.text, None);
}

/// A matching requester-directed create result may select the created agent
/// only while the exact explicit-creation epoch still owns this attachment.
#[test]
fn matching_create_result_selects_only_owned_intent() {
    let mut renderer = renderer_for_agent_id_tests();
    let selected = renderer.current_agent_state();
    let request = crate::ui_prompt::create_user_agent_prompt(
        &"s1".parse().expect("valid session id"),
        "engineer",
        "hello",
        CreateUserAgentPromptOptions::default(),
    );
    {
        let mut intent = selected.lock().expect("selection intent");
        *intent = SelectionIntent::test_creating(7, request.clone(), 7, 0);
    }
    renderer.handle(&tau_proto::Event::UiCreateAgentResult(
        tau_proto::UiCreateAgentResult {
            request_id: request.request_id,
            session_id: request.session_id,
            outcome: tau_proto::UiCreateAgentOutcome::Created {
                agent_id: agent_id("created-agent"),
                initial_prompt: tau_proto::UiCreateAgentInitialPrompt::Queued,
            },
        },
    ));

    let intent = selected.lock().expect("selection intent");
    assert_eq!(
        intent.selected_agent_id().map(tau_proto::AgentId::as_str),
        Some("created-agent")
    );
    assert!(!intent.has_pending_create());
    assert_eq!(
        renderer
            .displayed_agent_id_for_test()
            .map(tau_proto::AgentId::as_str),
        Some("created-agent")
    );
}

/// Navigation or editing after create submission invalidates result ownership,
/// so a delayed result cannot steal selection or overwrite the newer draft.
#[test]
fn delayed_create_result_preserves_newer_local_intent() {
    let (_term, handle, _vt) = Term::new_virtual(
        80,
        24,
        "> ",
        Box::new(std::io::sink()),
        tau_cli_term::CursorShape::Bar,
    );
    handle.set_buffer("newer draft".to_owned(), "newer draft".len());
    let mut renderer = super::EventRenderer::new(
        handle,
        tau_cli_term::CompletionData::new(),
        crate::tests::cli_test_theme(),
    );
    let selected = renderer.current_agent_state();
    let request = crate::ui_prompt::create_user_agent_prompt(
        &"s1".parse().expect("valid session id"),
        "engineer",
        "submitted text",
        CreateUserAgentPromptOptions::default(),
    );
    {
        let mut intent = selected.lock().expect("selection intent");
        *intent = SelectionIntent::test_viewing_with_pending_create(
            9,
            agent_id("local-agent"),
            "newer draft",
            request.clone(),
            8,
            0,
        );
    }
    renderer.handle(&tau_proto::Event::UiCreateAgentResult(
        tau_proto::UiCreateAgentResult {
            request_id: request.request_id,
            session_id: request.session_id,
            outcome: tau_proto::UiCreateAgentOutcome::Created {
                agent_id: agent_id("created-agent"),
                initial_prompt: tau_proto::UiCreateAgentInitialPrompt::Queued,
            },
        },
    ));

    let intent = selected.lock().expect("selection intent");
    assert_eq!(
        intent.selected_agent_id().map(tau_proto::AgentId::as_str),
        Some("local-agent")
    );
    assert_eq!(intent.editable_draft(), "newer draft");
    assert!(!intent.has_pending_create());
}

/// A raw editor mutation between create-result claiming and publication
/// prevents a rejected create from overwriting the newer buffer.
#[test]
fn rejected_create_midpoint_buffer_mutation_blocks_draft_restore() {
    let (_term, handle, _vt) = Term::new_virtual(
        80,
        24,
        "> ",
        Box::new(std::io::sink()),
        tau_cli_term::CursorShape::Bar,
    );
    let mut renderer = super::EventRenderer::new(
        handle.clone(),
        tau_cli_term::CompletionData::new(),
        crate::tests::cli_test_theme(),
    );
    let selected = renderer.current_agent_state();
    let request = crate::ui_prompt::create_user_agent_prompt(
        &"s1".parse().expect("valid session id"),
        "engineer",
        "rejected text",
        CreateUserAgentPromptOptions::default(),
    );
    {
        let mut intent = selected.lock().expect("selection intent");
        *intent = SelectionIntent::test_creating(4, request.clone(), 4, 0);
    }
    let effect = renderer.claim_ui_create_result(&tau_proto::UiCreateAgentResult {
        request_id: request.request_id,
        session_id: request.session_id,
        outcome: tau_proto::UiCreateAgentOutcome::Rejected {
            agent_id: Some(agent_id("committed-agent")),
            reason: tau_proto::UiCreateAgentRejection::InitialPromptFailed,
            message: "initial prompt rejected".to_owned(),
        },
    });
    handle.set_buffer("newer draft".to_owned(), "newer draft".len());

    renderer.apply_ui_create_result_effect(&effect);

    assert_eq!(handle.get_buffer(), "newer draft");
    assert_eq!(
        renderer
            .current_agent_state()
            .lock()
            .expect("selection intent")
            .selected_agent_id()
            .map(tau_proto::AgentId::as_str),
        Some("committed-agent")
    );
}

/// A create whose agent committed but whose initial prompt later fails restores
/// the exact text only while the created-agent epoch still owns the editor.
#[test]
fn created_initial_prompt_failure_restores_owned_draft() {
    const SECRET: &str = "PRIVATE_INITIAL_PROMPT";
    let (term, handle, _input) = Term::new_virtual(
        80,
        24,
        "> ",
        Box::new(std::io::sink()),
        tau_cli_term::CursorShape::Bar,
    );
    handle.set_sensitive_prompt_policy(crate::chat::redact_sensitive_draft);
    handle.set_buffer(format!(":email auth google finish {SECRET}"), 0);
    handle.set_buffer(SECRET.to_owned(), SECRET.len());
    assert!(matches!(
        term.trigger_submit_or_accept_completion(),
        tau_cli_term_raw::Event::Line(line, _) if line == SECRET
    ));
    let editor_revision = handle.last_submitted_buffer_revision().expect("submission");
    let mut renderer = super::EventRenderer::new(
        handle.clone(),
        tau_cli_term::CompletionData::new(),
        crate::tests::cli_test_theme(),
    );
    let selected = renderer.current_agent_state();
    let request = crate::ui_prompt::create_user_agent_prompt(
        &"s1".parse().expect("valid session id"),
        "engineer",
        SECRET,
        CreateUserAgentPromptOptions::default(),
    );
    let request_id = request.request_id.clone();
    let ctx_id = request.ctx_id.clone().expect("create prompt context");
    {
        let mut intent = selected.lock().expect("selection intent");
        *intent = SelectionIntent::test_creating(3, request.clone(), 3, editor_revision);
    }
    let drafts = path_std_sync::Arc::new((
        path_std_sync::Mutex::new(DraftSlot {
            send_content: true,
            ..Default::default()
        }),
        path_std_sync::Condvar::new(),
    ));
    renderer.set_draft_retargeter(
        drafts.clone(),
        path_std_sync::Arc::new(path_std_sync::Mutex::new("s1".parse().expect("session"))),
    );
    renderer.handle(&tau_proto::Event::UiCreateAgentResult(
        tau_proto::UiCreateAgentResult {
            request_id: request.request_id,
            session_id: request.session_id,
            outcome: tau_proto::UiCreateAgentOutcome::Created {
                agent_id: agent_id("created-agent"),
                initial_prompt: tau_proto::UiCreateAgentInitialPrompt::Queued,
            },
        },
    ));
    renderer.handle(&tau_proto::Event::AgentPromptFailed(
        tau_proto::AgentPromptFailed {
            recalled: false,
            request_id,
            agent_id: agent_id("created-agent"),
            ctx_id,
            stage: tau_proto::AgentPromptFailureStage::Submission,
            message: "initial prompt failed".to_owned(),
        },
    ));

    assert_eq!(handle.get_buffer(), SECRET);
    let intent = selected.lock().expect("selection intent");
    assert_eq!(intent.editable_draft(), SECRET);
    assert!(!intent.has_pending_initial_prompt());
    let slot = drafts.0.lock().expect("drafts");
    let (_, draft) = slot.pending.as_ref().expect("recovered draft snapshot");
    assert_eq!(draft.target_agent_id, Some(agent_id("created-agent")));
    assert_eq!(draft.text, None);
}

/// A raw editor mutation between initial-prompt failure claiming and
/// publication prevents recovery text from overwriting the newer buffer.
#[test]
fn initial_prompt_failure_midpoint_buffer_mutation_blocks_draft_restore() {
    let (_term, handle, _vt) = Term::new_virtual(
        80,
        24,
        "> ",
        Box::new(std::io::sink()),
        tau_cli_term::CursorShape::Bar,
    );
    let renderer = super::EventRenderer::new(
        handle.clone(),
        tau_cli_term::CompletionData::new(),
        crate::tests::cli_test_theme(),
    );
    let selected = renderer.current_agent_state();
    {
        let mut intent = selected.lock().expect("selection intent");
        *intent = SelectionIntent::test_viewing_with_initial_prompt(
            6,
            agent_id("created-agent"),
            "create-ctx".to_owned(),
            "create-request".to_owned(),
            "retry text".to_owned(),
            0,
        );
    }
    let recovery = renderer.claim_initial_create_prompt_lifecycle(
        &tau_proto::Event::AgentPromptFailed(tau_proto::AgentPromptFailed {
            recalled: false,
            request_id: "create-request".to_owned(),
            agent_id: agent_id("created-agent"),
            ctx_id: "create-ctx".to_owned(),
            stage: tau_proto::AgentPromptFailureStage::Submission,
            message: "failed".to_owned(),
        }),
    );
    handle.set_buffer("newer draft".to_owned(), "newer draft".len());

    let recovery = recovery.expect("owned recovery");
    assert!(!renderer.restore_create_draft_if_owned(
        &recovery.text,
        recovery.intent_epoch,
        &recovery.target,
        recovery.editor_revision
    ));
    assert_eq!(handle.get_buffer(), "newer draft");
}

/// Cold attach folds routine current-state diagnostics silently, preserves
/// alert-purpose warnings, and publishes one combined attached-session line.
#[test]
fn cold_attach_suppresses_routine_snapshots_and_announces_session_once() {
    let (_term, handle, vt) = crate::tests::setup(100, 24);
    let mut renderer = super::EventRenderer::new(
        handle.clone(),
        tau_cli_term::CompletionData::new(),
        crate::tests::cli_test_theme(),
    );
    renderer.set_started_session(false);
    handle.redraw_sync();
    renderer.set_cold_attach_redraw(Some(handle.suppress_redraws()));
    let generation = vt.frame_generation();
    renderer.handle_cold_attach_replay_socket_delivery(
        &tau_proto::Event::SessionStarted(tau_proto::SessionStarted {
            session_id: "s1".parse().expect("valid session id"),
            reason: tau_proto::SessionStartReason::Resume,
        }),
        tau_proto::UnixMicros::new(0),
        RendererDeliveryId::new(9),
    );
    renderer.handle_cold_attach_replay_socket_delivery(
        &tau_proto::Event::HarnessSessionDir(tau_proto::HarnessSessionDir {
            session_id: "s1".parse().expect("valid session id"),
            path: "/tmp/s1".into(),
            status: tau_proto::SessionDirStatus::New,
        }),
        tau_proto::UnixMicros::new(0),
        RendererDeliveryId::new(10),
    );
    renderer.handle_cold_attach_replay_socket_delivery(
        &tau_proto::Event::HarnessAgentContextInitialized(
            tau_proto::HarnessAgentContextInitialized {
                discovery_revision: 0,
                discovery_refreshes: Vec::new(),
                discovery_diagnostics: Vec::new(),
                effective_skills: vec![tau_proto::DiscoveryEffectiveSkill {
                    visibility: Default::default(),
                    name: "restored-skill".into(),
                    description: "frozen completion from cold attach".to_owned(),
                    source: tau_proto::DiscoveryEffectiveSkillSource::BuiltIn,
                    add_to_prompt: false,
                    user_invocable: true,
                    disable_model_invocation: false,
                    argument_hint: None,
                }],
                session_id: "s1".parse().expect("valid session id"),
                agent_id: agent_id("agent-a"),
                agent_initialization_id: "init-a".parse().expect("valid initialization id"),
                listed_skills: Vec::new(),
                agents_files: vec![tau_proto::DiscoveryAgentsFileSummary {
                    display_path: None,
                    file_path: "/tmp/AGENTS.md".into(),
                    lines: 1,
                    bytes: 10,
                }],
            },
        ),
        tau_proto::UnixMicros::new(1),
        RendererDeliveryId::new(1),
    );
    renderer.handle_cold_attach_replay_socket_delivery(
        &tau_proto::Event::HarnessNotice(tau_proto::HarnessNotice::alert(
            tau_proto::notice_kind::HARNESS_NOTICE,
            "replay warning",
            tau_proto::NoticeLevel::Warning,
        )),
        tau_proto::UnixMicros::new(2),
        RendererDeliveryId::new(2),
    );
    renderer.handle_attach_replay_complete_socket_delivery(
        &tau_proto::Event::SessionReplayComplete(tau_proto::SessionReplayComplete {
            main_agent_id: None,
            session_id: "s1".parse().expect("valid session id"),
            error: None,
        }),
        InitialAttachTarget::Overview,
        tau_proto::UnixMicros::new(3),
        RendererDeliveryId::new(3),
    );
    vt.wait_for_frame_containing_after(generation, "attached session: s1, dir: /tmp/s1/");
    let screen = vt.screen_text(100);
    assert!(!screen.iter().any(|row| row.contains("/tmp/AGENTS.md")));
    assert!(
        screen
            .iter()
            .any(|row| row.contains("attached session: s1, dir: /tmp/s1/")),
        "{screen:?}"
    );
    let output = screen.join("\n");
    assert_eq!(output.matches("attached session:").count(), 1);
    assert!(
        screen
            .iter()
            .any(|row| row.trim_end() == "▤ attached session: s1, dir: /tmp/s1/"),
        "{screen:?}"
    );
    assert!(!output.contains("session dir:"));
    assert!(!output.contains("live updates below"));
    handle.redraw_sync();
    assert!(vt.screen_contains(100, "replay warning"));
    renderer.switch_agent(agent_id("agent-a"));
    let completion = renderer.skill_arg_completer(Default::default())(&[""]);
    assert_eq!(completion.len(), 1);
    assert_eq!(completion[0].value, "restored-skill");
}

/// A proven-empty startup composer adopts its first agent without a full redraw
/// or scrollback loss, while the later explicit `:new` transition still clears
/// the previous agent view.
#[test]
fn fresh_first_agent_keeps_startup_scrollback_but_later_new_clears_it() {
    check_fresh_first_agent_transcript(None);
}

/// A real work-status row must survive selection even if it reaches the
/// still-hidden agent before the create result.
#[test]
fn fresh_first_agent_keeps_work_status_published_before_create_result() {
    check_fresh_first_agent_transcript(Some("Early work status"));
}

fn check_fresh_first_agent_transcript(early_work_title: Option<&str>) {
    let (_term, handle, vt) = crate::tests::setup(80, 8);
    let mut renderer = super::EventRenderer::new(
        handle.clone(),
        tau_cli_term::CompletionData::new(),
        crate::tests::cli_test_theme(),
    );
    renderer.handle(&tau_proto::Event::SessionStarted(
        tau_proto::SessionStarted {
            session_id: "fresh-session".parse().expect("valid session id"),
            reason: tau_proto::SessionStartReason::Initial,
        },
    ));
    renderer.handle(&tau_proto::Event::HarnessNotice(
        tau_proto::HarnessNotice::alert(
            tau_proto::notice_kind::HARNESS_NOTICE,
            "startup scrollback canary\nline 2\nline 3\nline 4\nline 5\nline 6\nline 7\nline 8\nline 9",
            tau_proto::NoticeLevel::Info,
        ),
    ));
    renderer.handle(&tau_proto::Event::ExtensionStarting(
        tau_proto::ExtensionStarting {
            extension_name: "startup-extension".parse().expect("valid extension name"),
            instance_id: 1.into(),
            pid: Some(123),
        },
    ));
    renderer.handle_attach_replay_complete_socket_delivery(
        &tau_proto::Event::SessionReplayComplete(tau_proto::SessionReplayComplete {
            main_agent_id: None,
            session_id: "fresh-session".parse().expect("valid session id"),
            error: None,
        }),
        InitialAttachTarget::FreshSession,
        tau_proto::UnixMicros::new(1),
        RendererDeliveryId::new(1),
    );
    handle.redraw_sync();
    assert!(vt.scrollback_contains(80, 40, "startup scrollback canary"));
    let before_first_agent = handle.full_render_count();

    let first_agent = agent_id("first-agent");
    let request = crate::ui_prompt::create_user_agent_prompt(
        &"fresh-session".parse().expect("valid session id"),
        "engineer",
        "first prompt",
        CreateUserAgentPromptOptions::default(),
    );
    renderer
        .current_agent_state()
        .lock()
        .expect("selection intent")
        .stage_create(request.clone(), handle.get_buffer_revision(), None)
        .expect("fresh composer accepts the initial create");
    renderer.handle(&tau_proto::Event::AgentStarted(tau_proto::AgentStarted {
        agent_id: first_agent.clone(),
        parent_agent: None,
        role: "engineer".to_owned(),
        display_name: None,
        creator: Some(tau_proto::AgentCreator::default()),
        metadata: Vec::new(),
        ephemeral: false,
    }));
    renderer.handle(&tau_proto::Event::HarnessAgentContextInitialized(
        tau_proto::HarnessAgentContextInitialized {
            session_id: request.session_id.clone(),
            agent_id: first_agent.clone(),
            agent_initialization_id: "first-init".parse().expect("valid initialization id"),
            discovery_revision: 0,
            discovery_refreshes: Vec::new(),
            discovery_diagnostics: Vec::new(),
            effective_skills: Vec::new(),
            listed_skills: Vec::new(),
            agents_files: Vec::new(),
        },
    ));
    if let Some(title) = early_work_title {
        renderer.handle(&tau_proto::Event::AgentStatsUpdated(
            tau_proto::AgentStatsUpdated {
                session_id: request.session_id.clone(),
                agent_id: first_agent.clone(),
                work_status: tau_proto::WorkStatusSnapshot::new(
                    tau_proto::AgentWorkStatusPhase::Blocked,
                    Some(title.to_owned()),
                )
                .expect("canonical status"),
                navigation_mode: tau_proto::AgentNavigationMode::Active,
                runtime_state: tau_proto::AgentRuntimeState::Idle,
                turn_activity: tau_proto::AgentTurnActivity::Idle,
                tools: Default::default(),
                context: Default::default(),
                inner_turns_total: None,
                queued_context_items: None,
                estimated_api_cost: Default::default(),
                creator_subtree_estimated_api_cost: Default::default(),
            },
        ));
        handle.redraw_sync();
        assert!(!vt.screen_contains(80, &format!("status blocked - {title}")));
    }
    renderer.handle(&tau_proto::Event::UiCreateAgentResult(
        tau_proto::UiCreateAgentResult {
            request_id: request.request_id,
            session_id: request.session_id,
            outcome: tau_proto::UiCreateAgentOutcome::Created {
                agent_id: first_agent.clone(),
                initial_prompt: tau_proto::UiCreateAgentInitialPrompt::Queued,
            },
        },
    ));
    handle.redraw_sync();

    assert_eq!(renderer.displayed_agent_id_for_test(), Some(&first_agent));
    if let Some(title) = early_work_title {
        assert!(vt.screen_contains(80, &format!("status blocked - {title}")));
        return;
    }
    assert_eq!(
        handle.full_render_count(),
        before_first_agent,
        "the implicit first-agent transition must append without a full redraw"
    );
    assert!(vt.scrollback_contains(80, 40, "startup scrollback canary"));
    assert!(vt.screen_contains(80, "extension startup-extension starting"));

    renderer.clear_selected_agent();
    handle.redraw_sync();

    assert!(
        handle.full_render_count() > before_first_agent,
        "explicit :new must still replace the selected agent view"
    );
    assert!(!vt.screen_contains(80, "startup scrollback canary"));
}

/// Selecting the main before the first prompt adopts startup output only in
/// a newly launched session. Resume and cold attach still select a separate
/// transcript even when main has only metadata.
#[test]
fn initial_main_selection_adopts_startup_only_for_a_fresh_launch() {
    for (mode, fresh_launch, cold_attach) in [
        ("fresh launch", true, false),
        ("resume", false, false),
        ("cold attach", false, true),
    ] {
        check_initial_main_selection(mode, fresh_launch, cold_attach);
    }
}

fn check_initial_main_selection(mode: &str, fresh_launch: bool, cold_attach: bool) {
    let (_term, handle, vt) = crate::tests::setup(80, 24);
    let mut renderer = EventRenderer::new(
        handle.clone(),
        tau_cli_term::CompletionData::new(),
        crate::tests::cli_test_theme(),
    );
    renderer.set_started_session(!cold_attach);
    if fresh_launch {
        renderer.mark_fresh_session_launch();
    }
    renderer.handle(&tau_proto::Event::HarnessNotice(
        tau_proto::HarnessNotice::alert(
            tau_proto::notice_kind::HARNESS_NOTICE,
            "overview-only output",
            tau_proto::NoticeLevel::Info,
        ),
    ));
    handle.redraw_sync();
    assert!(vt.screen_contains(80, "overview-only output"));
    let before_selection = handle.full_render_count();

    let existing_agent = agent_id("existing-agent");
    let started = tau_proto::Event::AgentStarted(tau_proto::AgentStarted {
        agent_id: existing_agent.clone(),
        parent_agent: None,
        role: "engineer".to_owned(),
        display_name: None,
        creator: Some(tau_proto::AgentCreator::default()),
        metadata: Vec::new(),
        ephemeral: false,
    });
    let recorded_at = tau_proto::UnixMicros::new(1);
    let delivery_id = RendererDeliveryId::new(1);
    if cold_attach {
        renderer.handle_cold_attach_replay_socket_delivery(&started, recorded_at, delivery_id);
    } else {
        renderer.handle_owner_catch_up_socket_delivery(&started, recorded_at, delivery_id, true);
    }
    renderer.handle_attach_agent_selection_socket_delivery(
        &tau_proto::Event::SessionReplayComplete(tau_proto::SessionReplayComplete {
            main_agent_id: Some(existing_agent.clone()),
            session_id: "existing-session".parse().expect("valid session id"),
            error: None,
        }),
        &existing_agent,
        tau_proto::UnixMicros::new(2),
        RendererDeliveryId::new(2),
    );
    handle.redraw_sync();
    assert_eq!(
        renderer.displayed_agent_id_for_test(),
        Some(&existing_agent),
        "{mode}"
    );
    assert_eq!(
        vt.screen_contains(80, "overview-only output"),
        fresh_launch,
        "{mode}"
    );
    if fresh_launch {
        assert_eq!(handle.full_render_count(), before_selection, "{mode}");
        return;
    }

    renderer.clear_selected_agent();
    handle.redraw_sync();
    assert!(vt.screen_contains(80, "overview-only output"));
}

/// A late optional roster result remains overview-owned across unique automatic
/// selection and never contaminates the selected agent transcript.
#[test]
fn attach_roster_survives_return_to_overview_without_agent_contamination() {
    let (_term, handle, vt) = crate::tests::setup(100, 24);
    let mut renderer = super::EventRenderer::new(
        handle.clone(),
        tau_cli_term::CompletionData::new(),
        crate::tests::cli_test_theme(),
    );
    renderer.switch_agent(agent_id("agent-a"));
    renderer.show_attach_roster(&[tau_proto::SessionAgentListEntry {
        agent_id: agent_id("historical-agent"),
        lifecycle: tau_proto::SessionAgentLifecycle::Unloaded,
        persistence: tau_proto::SessionAgentPersistence::Durable,
        facts: tau_proto::SessionAgentFacts::Missing,
        work_status: None,
        turn_activity: None,
    }]);
    handle.redraw_sync();
    assert!(!vt.screen_contains(100, "historical-agent"));

    renderer.clear_selected_agent();
    handle.redraw_sync();
    assert!(vt.screen_contains(100, "historical-agent"));

    renderer.switch_agent(agent_id("agent-a"));
    handle.redraw_sync();
    assert!(!vt.screen_contains(100, "historical-agent"));
}

fn agent_message(sender_id: &str, recipient: &str, message: &str) -> tau_proto::Event {
    tau_proto::Event::AgentMessageSent(tau_proto::AgentMessageSent {
        peer_address: None,
        review_recipient: None,
        message_id: tau_proto::AgentMessageId::parse(format!("msg-{sender_id}-{recipient}"))
            .expect("test message id must satisfy the identifier grammar"),
        sender_id: agent_id(sender_id),
        recipient: tau_proto::AgentMessageRecipient::Agent {
            agent_id: agent_id(recipient),
        },
        kind: tau_proto::AgentMessageKind::Message,
        sender_notice: None,
        message: message.to_owned().into(),
    })
}

fn received_agent_message(
    sender_id: &str,
    sender_session_id: Option<&str>,
    recipient_id: &str,
    message: &str,
) -> tau_proto::Event {
    tau_proto::Event::AgentMessageReceived(tau_proto::AgentMessageReceived {
        delivery_delay: None,
        peer_address: None,
        intended_recipient: None,
        route_request: None,
        peer_review: None,
        message_id: tau_proto::AgentMessageId::parse(format!(
            "received-{sender_id}-{recipient_id}"
        ))
        .expect("test identifier must satisfy its grammar"),
        sender_id: agent_id(sender_id),
        sender_session_id: sender_session_id.map(|value| {
            value
                .parse()
                .expect("test session id must satisfy its grammar")
        }),
        cli_origin: None,
        recipient_id: agent_id(recipient_id),
        kind: tau_proto::AgentMessageKind::Message,
        watch_provider_status: None,
        watch_work_status: None,
        watch_long_wait: None,
        watch_lifecycle: None,
        sender_notice: None,
        recipient_notice: None,
        message: message.to_owned().into(),
    })
}

fn block_text(block: &tau_cli_term::StyledBlock) -> String {
    block
        .content
        .spans()
        .iter()
        .map(|span| span.text.as_str())
        .collect()
}

/// Typed notice headings retain their italic style, while timer bodies and
/// generic internal prompt payloads use the independent nonitalic body style.
#[test]
fn typed_internal_notice_classifications_resolve_italic_style() {
    let mut renderer = renderer_for_agent_id_tests();
    renderer.presentation.show_internal_prompts = true;
    let blocks = [
        (
            "context-size alert",
            renderer.context_size_alert_block("compact soon"),
        ),
        (
            "timer wakeup",
            renderer.timer_wakeup_block(Some("review"), Some("Timer `review` fired."), None),
        ),
    ];

    for (classification, block) in blocks {
        assert!(
            block.content.spans()[0].style.italic,
            "{classification} heading must use the dedicated internal-notice style"
        );
    }
    let internal = renderer.render_source_aware_prompt_block(
        &tau_proto::PromptSubmissionSource::HarnessInternal,
        "status reminder",
    );
    assert!(
        internal
            .content
            .spans()
            .iter()
            .all(|span| !span.style.italic)
    );
}

/// Large hidden transcripts must fold one event without cloning the selected
/// terminal snapshot; this guards the permanent-freeze amplification found
/// under sustained multi-agent traffic.
#[test]
fn generated_multi_agent_load_avoids_hidden_terminal_snapshot_clones() {
    let (_term, handle, _input) = Term::new_virtual(
        80,
        24,
        "> ",
        Box::new(std::io::sink()),
        tau_cli_term::CursorShape::Bar,
    );
    let mut renderer = super::EventRenderer::new(
        handle.clone(),
        tau_cli_term::CompletionData::new(),
        crate::tests::cli_test_theme(),
    );
    renderer.switch_agent(agent_id("worker-0"));

    for agent_index in 0..8 {
        let agent_id = format!("worker-{agent_index}");
        if agent_index == 0 {
            for block_index in 0..6_250 {
                renderer.resources.handle.print_output(
                    "generated-load",
                    tau_cli_term::StyledBlock::new(format!("{agent_id}:{block_index}")),
                );
            }
            continue;
        }
        let mut state = super::AgentUiState::default();
        for block_index in 0..6_250 {
            state.output.print_output(
                "generated-load",
                tau_cli_term::StyledBlock::new(format!("{agent_id}:{block_index}")),
            );
        }
        renderer.selection.agents_ui_state.insert(
            tau_proto::AgentId::parse(&agent_id).expect("generated agent id"),
            state,
        );
    }

    let snapshots_before = handle.output_snapshot_count();
    let blocks_before = (1..8)
        .map(|agent_index| {
            renderer.selection.agents_ui_state[format!("worker-{agent_index}").as_str()]
                .output
                .block_count()
        })
        .collect::<Vec<_>>();
    for agent_index in 1..8 {
        renderer.handle(&agent_message(
            &format!("worker-{agent_index}"),
            "worker-0",
            "generated update",
        ));
    }

    assert_eq!(handle.output_snapshot_count(), snapshots_before);
    for (agent_index, blocks_before) in (1..8).zip(blocks_before) {
        assert_eq!(
            renderer.selection.agents_ui_state[format!("worker-{agent_index}").as_str()]
                .output
                .block_count(),
            blocks_before + 1
        );
    }
}

/// Sender projections remain owned by the sending agent instead of falling
/// back to the currently selected agent after user broadcasts are removed.
#[test]
fn agent_id_for_event_routes_sent_message_to_sender() {
    let mut renderer = renderer_for_agent_id_tests();
    renderer.selection.current_agent_id = Some(agent_id("current-agent"));

    let resolved = renderer.agent_id_for_event_for_test(&agent_message(
        "sender-agent",
        "recipient-agent",
        "visible message",
    ));

    assert_eq!(resolved, Some(agent_id("sender-agent")));
}

/// Tool events may be attributed from prior metadata or from the event's
/// embedded agent id. This keeps both paths covered while splitting the
/// dispatcher into smaller resolver helpers.
#[test]
fn agent_id_for_event_resolves_tool_metadata_and_started_fallback() {
    let mut renderer = renderer_for_agent_id_tests();
    renderer
        .event_owners
        .tool_agents
        .insert("known-call".into(), agent_id("metadata-agent"));

    let known_started = tau_proto::Event::ToolStarted(tau_proto::ToolStarted {
        model_visible_name: None,
        parent_call_id: None,
        invocation_policy: tau_proto::ToolInvocationPolicy::default(),
        call_id: "known-call".into(),
        tool_name: tau_proto::ToolName::new("read"),
        arguments: tau_proto::CborValue::Null,
        agent_id: agent_id("started-agent"),
        originator: tau_proto::PromptOriginator::User,
    });
    let unknown_started = tau_proto::Event::ToolStarted(tau_proto::ToolStarted {
        model_visible_name: None,
        parent_call_id: None,
        invocation_policy: tau_proto::ToolInvocationPolicy::default(),
        call_id: "unknown-call".into(),
        tool_name: tau_proto::ToolName::new("read"),
        arguments: tau_proto::CborValue::Null,
        agent_id: agent_id("started-agent"),
        originator: tau_proto::PromptOriginator::User,
    });

    assert_eq!(
        renderer.agent_id_for_event_for_test(&known_started),
        Some(agent_id("metadata-agent"))
    );
    assert_eq!(
        renderer.agent_id_for_event_for_test(&unknown_started),
        Some(agent_id("started-agent"))
    );
}

/// Ordinary and reconstructed tool starts never claim an attachment's input
/// target; only explicit local intent or the attach boundary may do so.
#[test]
fn reconstructed_tool_start_does_not_select_from_empty() {
    let owner = agent_id("started-agent");
    let user_start = tau_proto::Event::ToolStarted(tau_proto::ToolStarted {
        model_visible_name: None,
        parent_call_id: None,
        invocation_policy: tau_proto::ToolInvocationPolicy::default(),
        call_id: "user-call".into(),
        tool_name: tau_proto::ToolName::new("read"),
        arguments: tau_proto::CborValue::Null,
        agent_id: owner.clone(),
        originator: tau_proto::PromptOriginator::User,
    });
    let mut ordinary = renderer_for_agent_id_tests();
    ordinary.handle_socket_delivery(
        &user_start,
        tau_proto::UnixMicros::new(1),
        RendererDeliveryId::new(1),
    );
    assert_eq!(ordinary.selection.current_agent_id, None);
    assert_eq!(ordinary.selection.displayed_agent_id, None);

    let mut reconstructed = renderer_for_agent_id_tests();
    reconstructed.handle_reconstructed_tool_start_socket_delivery(
        &user_start,
        &owner,
        tau_proto::UnixMicros::new(1),
        RendererDeliveryId::new(1),
    );
    assert_eq!(reconstructed.selection.current_agent_id, None);
    assert_eq!(reconstructed.selection.displayed_agent_id, None);

    let extension_start = tau_proto::Event::ToolStarted(tau_proto::ToolStarted {
        model_visible_name: None,
        parent_call_id: None,
        invocation_policy: tau_proto::ToolInvocationPolicy::default(),
        call_id: "extension-call".into(),
        tool_name: tau_proto::ToolName::new("read"),
        arguments: tau_proto::CborValue::Null,
        agent_id: owner.clone(),
        originator: tau_proto::PromptOriginator::Extension {
            name: tau_proto::ExtensionName::parse("fixture").expect("valid extension name"),
            query_id: "query-1".to_owned(),
        },
    });
    let mut extension = renderer_for_agent_id_tests();
    extension.handle_reconstructed_tool_start_socket_delivery(
        &extension_start,
        &owner,
        tau_proto::UnixMicros::new(1),
        RendererDeliveryId::new(1),
    );
    assert_eq!(extension.selection.current_agent_id, None);
    assert_eq!(extension.selection.displayed_agent_id, None);
}

/// Shell progress can omit an explicit target and rely on metadata learned
/// from the command request. The resolver must still use that map after the
/// shell-specific branch was extracted out of the large event match.
#[test]
fn agent_id_for_event_resolves_shell_progress_from_learned_metadata() {
    let mut renderer = renderer_for_agent_id_tests();
    renderer.event_owners.shell_agents.insert(
        tau_proto::ShellCommandId::parse("cmd-1")
            .expect("test identifier must satisfy its grammar"),
        agent_id("shell-agent"),
    );

    let progress = tau_proto::Event::ShellCommandProgress(tau_proto::ShellCommandProgress {
        command_id: tau_proto::ShellCommandId::parse("cmd-1")
            .expect("test identifier must satisfy its grammar"),
        stream: tau_proto::ShellStream::Stdout,
        chunk: "output".to_owned(),
        target_agent_id: None,
    });

    assert_eq!(
        renderer.agent_id_for_event_for_test(&progress),
        Some(agent_id("shell-agent"))
    );
}
/// Initial-discovery deferral reuses one measured lightweight projection even
/// when the existing deferred event payload contains 8 MiB arguments.
#[test]
fn deferred_large_tool_terminal_reuses_one_lightweight_projection() {
    use std::sync::{Arc, Mutex};

    use tau_proto::{CborValue, ContentPart, ContextItem, ContextRole, MessageItem, ToolCallItem};

    use super::terminal_tool_calls::{TerminalToolCallWork, with_terminal_tool_call_work_observer};

    let large_unicode = "🦀".repeat(2 * 1024 * 1024);
    let large_raw = format!("{{\"payload\":\"{large_unicode}\"}}");
    let event = tau_proto::Event::ProviderResponseFinished(tau_proto::ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,
        agent_prompt_id: tau_proto::AgentPromptId::parse("large-deferred-prompt")
            .expect("valid prompt id"),
        agent_id: agent_id("large-agent"),
        output_items: vec![
            ContextItem::Message(MessageItem {
                provider_content: Vec::new(),
                role: ContextRole::Assistant,
                content: vec![ContentPart::HarnessInternalText {
                    authority: tau_proto::ContextAuthority::System,
                    envelope: None,
                    text: "mixed-item".to_owned(),
                }],
                phase: None,
                responses_raw_json: None,
            }),
            ContextItem::ToolCall(ToolCallItem {
                call_id: "large-deferred-call".into(),
                name: tau_proto::ToolName::new("custom_internal"),
                tool_type: tau_proto::ToolType::Custom,
                arguments: CborValue::Text(large_unicode),
                raw_arguments_json: Some(large_raw),
                responses_envelope: Some(tau_proto::ResponsesToolCallEnvelope {
                    item_id: Some("provider-item".to_owned()),
                    status: Some("completed".to_owned()),
                    extra_fields: Some(CborValue::Text("raw-sidecar-🦀".repeat(512))),
                }),
            }),
        ],
        stop_reason: tau_proto::ProviderStopReason::ToolCalls,
        error: None,
        failure_kind: None,
        context_limit_telemetry: None,
        interrupted_retry: false,
        accepted_trailer_text: Vec::new(),
        full_tool_call_displays: Vec::new(),
        streamed_tool_items: Vec::new(),
        final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
        recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        originator: tau_proto::PromptOriginator::User,
        usage: None,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
    });
    let observed = Arc::new(Mutex::new(Vec::new()));
    let observed_work = Arc::clone(&observed);
    let mut renderer = renderer_for_agent_id_tests();
    renderer
        .discovery
        .pending_initial_discovery
        .insert(agent_id("large-agent"), Vec::new());
    with_terminal_tool_call_work_observer(
        move |work| observed_work.lock().expect("work observations").push(work),
        || {
            renderer.handle(&event);
            renderer.show_agent_transcript(agent_id("large-agent"));
            renderer.flush_pending_initial_discovery();
        },
    );

    assert_eq!(
        *observed.lock().expect("work observations"),
        [TerminalToolCallWork {
            output_items_visited: 2,
            metadata_buffers_allocated: 1,
            metadata_slots_reserved: 1,
            metadata_fields_cloned: 2,
        }]
    );
    assert_eq!(
        renderer.event_owners.tool_agents["large-deferred-call"],
        agent_id("large-agent")
    );
    assert_eq!(renderer.test_active_tool_count(), 1);
}

/// Initial-discovery deferral must retain a provider-declared typed tool owner
/// until publication, so a later hidden progress event routes to that owner
/// rather than to the selected transcript.
#[test]
fn deferred_tool_ownership_routes_later_progress_after_publication() {
    let owner = agent_id("deferred-owner");
    let call_id: tau_proto::ToolCallId = "deferred-tool".into();
    let mut renderer = renderer_for_agent_id_tests();
    renderer.handle(&tau_proto::Event::HarnessAgentContextInitialized(
        tau_proto::HarnessAgentContextInitialized {
            discovery_revision: 0,
            discovery_refreshes: Vec::new(),
            discovery_diagnostics: Vec::new(),
            effective_skills: Vec::new(),
            session_id: tau_proto::SessionId::parse("session-one").expect("valid session id"),
            agent_id: owner.clone(),
            agent_initialization_id: tau_proto::AgentInitializationId::parse("owner-init")
                .expect("valid initialization id"),
            listed_skills: Vec::new(),
            agents_files: Vec::new(),
        },
    ));
    renderer.handle(&tau_proto::Event::ProviderResponseFinished(
        tau_proto::ProviderResponseFinished {
            dispatch_to_first_semantic_us: None,
            compaction_input_bytes: None,
            error_category: None,
            automatic_compaction_decision: None,
            estimated_api_cost_rates: None,
            estimated_api_cost_increment: None,
            agent_prompt_id: tau_proto::AgentPromptId::parse("deferred-tool-prompt")
                .expect("valid prompt id"),
            agent_id: owner.clone(),
            output_items: vec![tool_call(call_id.as_str())],
            stop_reason: tau_proto::ProviderStopReason::ToolCalls,
            error: None,
            failure_kind: None,
            context_limit_telemetry: None,
            interrupted_retry: false,
            accepted_trailer_text: Vec::new(),
            full_tool_call_displays: Vec::new(),
            streamed_tool_items: Vec::new(),
            final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
            recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
            output_length_disposition: tau_proto::OutputLengthDisposition::None,
            originator: tau_proto::PromptOriginator::User,
            usage: None,
            compaction_original_input_tokens: None,
            compaction_output_tokens: None,
            backend: None,
            provider_attempt: Default::default(),
            provider_response_id: None,
            ws_pool_delta: None,
        },
    ));
    renderer.switch_agent(owner.clone());
    renderer.switch_agent(agent_id("other-agent"));

    assert_eq!(
        renderer.agent_id_for_event_for_test(&tau_proto::Event::ToolProgress(
            tau_proto::ToolProgress {
                call_id,
                tool_name: tau_proto::ToolName::new("generic"),
                message: None,
                progress: None,
                display: None,
            },
        )),
        Some(owner.clone()),
        "deferred publication keeps later generic tool routing with its owner"
    );
}

/// UI I/O status values are compact because they live in the status bar.
/// Zero stays bare for the idle `io ↑0 ↓0` display, while nonzero byte
/// rates carry short binary unit suffixes.
#[test]
fn ui_io_rates_format_for_status_bar() {
    assert_eq!(super::format_ui_io_rate(0), "0");
    assert_eq!(super::format_ui_io_rate(999), "999B");
    assert_eq!(super::format_ui_io_rate(1024), "1K");
    assert_eq!(super::format_ui_io_rate(1536), "1.5K");
    assert_eq!(super::format_ui_io_rate(10 * 1024), "10K");
    assert_eq!(super::format_ui_io_rate(1024 * 1024 + 512 * 1024), "1.5M");
}

/// `:set show-messages` must continue to hide, summarize, or fully render
/// agent messages after removal of the user-broadcast recipient.
#[test]
fn show_messages_modes_map_agent_messages() {
    let cases = [
        (
            path_tau_config_settings::ShowMessages::None,
            MessageRenderMode::Hidden,
        ),
        (
            path_tau_config_settings::ShowMessages::SelfSummary,
            MessageRenderMode::Hidden,
        ),
        (
            path_tau_config_settings::ShowMessages::SelfFull,
            MessageRenderMode::Hidden,
        ),
        (
            path_tau_config_settings::ShowMessages::AllSummary,
            MessageRenderMode::Summary,
        ),
        (
            path_tau_config_settings::ShowMessages::AllFull,
            MessageRenderMode::Full,
        ),
    ];

    for (mode, expected_agent) in cases {
        assert_eq!(
            super::EventRenderer::message_render_mode(mode),
            expected_agent
        );
    }
}

/// Summary rendering intentionally carries no message body so private
/// content from summarized agent-agent messages cannot leak.
#[test]
fn agent_message_summary_excludes_body() {
    let message = agent_message("agent-a", "agent-b", "secret payload");

    let summary = renderer_for_agent_id_tests().agent_message_summary(&message);

    assert_eq!(summary, "Message from @agent-a to @agent-b");
    assert!(!summary.contains("secret payload"));
}

/// A startup terminal retires the provisional endpoint even when the immutable
/// creation fact committed before session membership failed.
#[test]
fn agent_start_failure_after_agent_started_retires_provisional_endpoint() {
    let agent_id = agent_id("failed-worker");
    let query_id = "failed-worker-query".to_owned();
    let mut renderer = renderer_for_agent_id_tests();
    renderer.handle(&tau_proto::Event::StartAgentAccepted(
        tau_proto::StartAgentAccepted {
            start_id: tau_proto::StartOperationId(1),
            query_id: query_id.clone(),
            agent_id: agent_id.clone(),
        },
    ));
    renderer.handle(&tau_proto::Event::AgentStarted(tau_proto::AgentStarted {
        creator: Some(tau_proto::AgentCreator::default()),
        agent_id: agent_id.clone(),
        parent_agent: None,
        role: "engineer".to_owned(),
        display_name: None,
        metadata: Vec::new(),
        ephemeral: false,
    }));

    renderer.handle(&tau_proto::Event::AgentStartFailed(
        tau_proto::AgentStartFailed {
            start_id: tau_proto::StartOperationId(1),
            agent_id: agent_id.clone(),
            phase: tau_proto::AgentStartPhase::SessionAgentLoaded,
            reason: tau_proto::AgentStartFailure::StorageAdmission,
        },
    ));

    assert!(
        !renderer
            .discovery
            .agent_navigation
            .lock()
            .expect("navigation")
            .is_live(&agent_id)
    );
    assert!(
        !renderer
            .known_agents()
            .lock()
            .expect("known agents")
            .contains(&agent_id.to_string())
    );
    assert_eq!(renderer.event_owners.query_agents.get(&query_id), None);
}

/// An explicitly named sender keeps its supplemental label even when that name
/// equals its operational role, while a manually created unnamed target is
/// rendered as its routing id without parentheses.
#[test]
fn agent_message_summary_omits_name_for_unnamed_target() {
    let message = agent_message("named-sender", "manual-target", "payload");
    let mut renderer = renderer_for_agent_id_tests();
    renderer.handle(&tau_proto::Event::AgentStarted(tau_proto::AgentStarted {
        creator: Some(tau_proto::AgentCreator::default()),

        agent_id: agent_id("named-sender"),
        parent_agent: None,
        role: "engineer".to_owned(),
        display_name: Some("engineer".to_owned()),
        metadata: Vec::new(),
        ephemeral: false,
    }));
    renderer.handle(&tau_proto::Event::AgentStarted(tau_proto::AgentStarted {
        creator: Some(tau_proto::AgentCreator::default()),

        agent_id: agent_id("manual-target"),
        parent_agent: None,
        role: "engineer-junior".to_owned(),
        display_name: None,
        metadata: Vec::new(),
        ephemeral: false,
    }));

    assert_eq!(
        renderer.agent_message_summary(&message),
        "Message from @named-sender (engineer) to @manual-target"
    );
}

/// Local message endpoints independently project authoritative restored agent
/// names while keeping both routing ids visible.
#[test]
fn agent_message_summary_projects_known_names_independently() {
    let message = agent_message("agent-a", "agent-b", "payload");
    let mut renderer = renderer_for_agent_id_tests();
    renderer.handle(&tau_proto::Event::AgentStarted(tau_proto::AgentStarted {
        creator: Some(tau_proto::AgentCreator::default()),

        agent_id: agent_id("agent-a"),
        parent_agent: None,
        role: "researcher".to_owned(),
        display_name: Some("something research".to_owned()),
        metadata: Vec::new(),
        ephemeral: false,
    }));
    assert_eq!(
        renderer.agent_message_summary(&message),
        "Message from @agent-a (something research) to @agent-b"
    );

    renderer.handle(&tau_proto::Event::AgentStarted(tau_proto::AgentStarted {
        creator: Some(tau_proto::AgentCreator::default()),

        agent_id: agent_id("agent-b"),
        parent_agent: None,
        role: "reviewer".to_owned(),
        display_name: Some("something else something".to_owned()),
        metadata: Vec::new(),
        ephemeral: false,
    }));
    assert_eq!(
        renderer.agent_message_summary(&message),
        "Message from @agent-a (something research) to @agent-b (something else something)"
    );
    renderer.handle(&tau_proto::Event::SessionAgentUnloaded(
        tau_proto::SessionAgentUnloaded {
            session_id: "session-1"
                .parse::<tau_proto::SessionId>()
                .expect("known-safe SessionId must be valid"),
            agent_id: agent_id("agent-b"),
        },
    ));
    assert_eq!(
        renderer.agent_message_summary(&message),
        "Message from @agent-a (something research) to @agent-b (something else something)",
        "unloading does not discard durable presentation metadata"
    );
}

/// Presentation metadata is visibly escaped, grapheme-safe, and bounded so a
/// task name cannot forge terminal lines or make plain output unbounded.
#[test]
fn agent_message_names_are_sanitized_and_bounded() {
    use unicode_width::UnicodeWidthStr as _;

    let message = agent_message("agent-a", "agent-b", "payload");
    let mut renderer = renderer_for_agent_id_tests();
    renderer.remember_agent_display_name(&agent_id("agent-a"), "x)(\\\"");
    let summary = renderer.agent_message_summary(&message);
    assert!(summary.contains(r"agent-a (x\u{0029}\u{0028}\u{005C}\u{0022})"));

    renderer.remember_agent_display_name(
        &agent_id("agent-a"),
        &format!("\n\u{1b}\u{202e}{}", "👩‍🚀".repeat(100)),
    );
    let summary = renderer.agent_message_summary(&message);
    assert!(summary.contains(r"\u{001B}\u{202E}"));
    assert!(summary.contains('…'));
    assert!(!summary.contains('\n'));
    assert!(!summary.contains('\u{1b}'));
    assert!(summary.width() <= 96);
}

/// Names that already contain their routing id are omitted rather than
/// duplicating or obscuring identity.
#[test]
fn agent_message_names_do_not_duplicate_agent_ids() {
    let message = agent_message("agent-a", "agent-b", "payload");
    let mut renderer = renderer_for_agent_id_tests();
    renderer.remember_agent_display_name(&agent_id("agent-a"), "agent-a");
    renderer.remember_agent_display_name(&agent_id("agent-b"), "review agent-b task");

    assert_eq!(
        renderer.agent_message_summary(&message),
        "Message from @agent-a to @agent-b"
    );
}

/// Cross-session identities never borrow a same-spelled local agent's name.
#[test]
fn peer_message_names_require_endpoint_authority() {
    let mut renderer = renderer_for_agent_id_tests();
    renderer.remember_agent_display_name(&agent_id("agent-b"), "local worker");
    let event = tau_proto::Event::AgentMessageSent(tau_proto::AgentMessageSent {
        peer_address: None,
        review_recipient: None,
        message_id: tau_proto::AgentMessageId::parse("peer-message")
            .expect("test identifier must satisfy its grammar"),
        sender_id: agent_id("agent-a"),
        recipient: tau_proto::AgentMessageRecipient::ExternalAgent {
            session_id: "remote-session"
                .parse::<tau_proto::SessionId>()
                .expect("known-safe SessionId must be valid"),
            agent_id: agent_id("agent-b"),
        },
        kind: tau_proto::AgentMessageKind::Message,
        sender_notice: None,
        message: "payload".to_owned().into(),
    });
    assert_eq!(
        renderer.agent_message_summary(&event),
        "Message from @agent-a to remote-session/@agent-b"
    );
    let tau_proto::Event::AgentMessageSent(mut sent) = event else {
        unreachable!()
    };
    use tau_proto::ExternalAgentMessageRecipient::{BareEntrypoint, Exact};
    for (address, label) in [
        (BareEntrypoint, "&remote-session (&remote-session/@agent-b)"),
        (
            Exact(agent_id("main")),
            "&remote-session/@main (&remote-session/@agent-b)",
        ),
        (Exact(agent_id("agent-b")), "&remote-session/@agent-b"),
    ] {
        sent.peer_address = Some(address);
        let event = tau_proto::Event::AgentMessageSent(sent.clone());
        renderer.selection.displayed_agent_id = None;
        assert_eq!(
            renderer.agent_message_summary(&event),
            format!("Message from @agent-a to {label}")
        );
        renderer.selection.displayed_agent_id = Some(agent_id("agent-a"));
        assert_eq!(
            renderer.agent_message_summary(&event),
            format!("Message to {label}")
        );
    }
}

/// Late authoritative name changes reproject presentation without mutating the
/// immutable semantic message event stored for transcript history.
#[test]
fn late_agent_name_updates_reproject_message_history() {
    let message = agent_message("agent-a", "agent-b", "semantic payload");
    let mut renderer = renderer_for_agent_id_tests();
    renderer.handle(&message);
    assert_eq!(
        renderer.agent_message_summary(&message),
        "Message from @agent-a to @agent-b"
    );

    renderer.handle(&tau_proto::Event::AgentDisplayNameSet(
        tau_proto::AgentDisplayNameSet {
            agent_id: agent_id("agent-b"),
            display_name: "new task".to_owned(),
        },
    ));
    assert_eq!(
        renderer.agent_message_summary(&message),
        "Message from @agent-a to @agent-b (new task)"
    );
    let stored = &renderer.transcript.history.message_history[0].event;
    assert_eq!(stored, &message);
    assert_eq!(
        super::EventRenderer::agent_message_body(stored),
        "semantic payload"
    );
}

/// Watched responses are ordinary messages, while watched prompts retain their
/// distinct lifecycle wording and both use supplemental endpoint labels.
#[test]
fn watch_content_summaries_preserve_wording_with_names() {
    let mut renderer = renderer_for_agent_id_tests();
    renderer.remember_agent_display_name(&agent_id("worker"), "research task");
    renderer.remember_agent_display_name(&agent_id("manager"), "coordination");
    let cases = [
        (
            tau_proto::AgentMessageKind::WatchResponse,
            "Message from @worker (research task) to @manager (coordination)",
        ),
        (
            tau_proto::AgentMessageKind::WatchPrompt,
            "Prompt to @worker (research task) observed by @manager (coordination)",
        ),
    ];
    for (kind, expected) in cases {
        let event = tau_proto::Event::AgentMessageSent(tau_proto::AgentMessageSent {
            peer_address: None,
            review_recipient: None,
            message_id: tau_proto::AgentMessageId::parse(format!("watch-{kind:?}"))
                .expect("test message id must satisfy the identifier grammar"),
            sender_id: agent_id("worker"),
            recipient: tau_proto::AgentMessageRecipient::Agent {
                agent_id: agent_id("manager"),
            },
            kind,
            sender_notice: None,
            message: "content".to_owned().into(),
        });
        assert_eq!(renderer.agent_message_summary(&event), expected);
    }
}

/// Selected transcript projections omit the endpoint already established by
/// the view while retaining the remote endpoint's task label.
#[test]
fn selected_agent_messages_show_only_the_remote_endpoint() {
    let mut renderer = renderer_for_agent_id_tests();
    renderer.remember_agent_display_name(&agent_id("worker"), "implementation");
    renderer.remember_agent_display_name(&agent_id("manager"), "coordination");
    renderer.selection.displayed_agent_id = Some(agent_id("manager"));
    let inbound = received_agent_message("worker", None, "manager", "inbound body");
    assert_eq!(
        block_text(&renderer.render_agent_message_block(&inbound)),
        "■ Message from @worker (implementation):\ninbound body"
    );

    let outbound = agent_message("manager", "worker", "outbound body");
    assert_eq!(
        block_text(&renderer.render_agent_message_block(&outbound)),
        "■ Message to @worker (implementation):\noutbound body"
    );
}

/// Sent, received, and watched prose share the static Markdown renderer and its
/// OSC 8 policy without parsing endpoint metadata or changing semantic
/// payloads.
#[test]
fn agent_message_prose_uses_markdown_only_in_the_body() {
    use tau_proto::AgentMessageKind;

    let body = "# Heading\n- **strong** _emphasis_ and `code`\n[link](https://example.com)\n\
                ```rust\nlet literal = \"**code**\";\n```\n\
                | a | b |\n| --- | ---: |\n| x | longer |";
    for osc8_links in [false, true] {
        let mut renderer = renderer_for_agent_id_tests();
        renderer.presentation.osc8_links = osc8_links;
        renderer.presentation.verbose_mode = true;
        renderer.presentation.show_messages = path_tau_config_settings::ShowMessages::AllFull;
        renderer.remember_agent_display_name(
            &agent_id("worker"),
            "**literal** [name](https://metadata.example)",
        );
        let expected_body = crate::markdown_render::markdown_block_with_osc8(
            &renderer.resources.theme,
            tau_themes::names::SYSTEM_INFO,
            body,
            osc8_links,
        );
        for kind in [
            AgentMessageKind::Message,
            AgentMessageKind::WatchPrompt,
            AgentMessageKind::WatchResponse,
        ] {
            for mut event in [
                agent_message("worker", "manager", body),
                received_agent_message("worker", None, "manager", body),
                received_agent_message("worker", Some("remote-session"), "manager", body),
            ] {
                match &mut event {
                    tau_proto::Event::AgentMessageSent(message) => message.kind = kind,
                    tau_proto::Event::AgentMessageReceived(message) => message.kind = kind,
                    _ => unreachable!(),
                }
                let original = event.clone();
                let header = renderer.submitted_agent_message_block(&event, true, false);
                let actual = renderer.render_agent_message_block(&event);
                let mut expected_header = header.content.spans().to_vec();
                let mut separator = expected_header.last().expect("plain header span").clone();
                separator.text = ":\n".to_owned();
                expected_header.push(separator);
                let header_len = expected_header.len();
                assert_eq!(&actual.content.spans()[..header_len], expected_header);
                assert_eq!(
                    &actual.content.spans()[header_len..],
                    expected_body.content.spans(),
                    "kind={kind:?}, osc8_links={osc8_links}"
                );
                assert_eq!(event, original);

                renderer.presentation.show_messages =
                    path_tau_config_settings::ShowMessages::AllSummary;
                assert_eq!(renderer.render_agent_message_block(&event), header);
                renderer.presentation.show_messages = path_tau_config_settings::ShowMessages::None;
                assert!(renderer.render_agent_message_block(&event).is_empty());
                renderer.presentation.show_messages =
                    path_tau_config_settings::ShowMessages::AllFull;
                if kind != AgentMessageKind::WatchPrompt {
                    renderer.presentation.verbose_mode = false;
                    assert_eq!(renderer.render_agent_message_block(&event), header);
                    renderer.presentation.verbose_mode = true;
                }
            }
        }
    }
}

/// Prose-looking external facts and internal notices remain literal, so this
/// feature cannot accidentally reinterpret their diagnostic payload or
/// metadata.
#[test]
fn external_facts_and_internal_notices_keep_literal_markdown() {
    let renderer = renderer_for_agent_id_tests();
    let body = "**literal** [link](https://example.com)";
    for block in [
        renderer.submitted_message_fact_block(format!("External `bridge` message:\n{body}")),
        renderer.render_source_aware_prompt_block(
            &tau_proto::PromptSubmissionSource::Extension {
                timer_fired: false,
                name: tau_proto::ExtensionName::parse("bridge").expect("valid extension name"),
            },
            body,
        ),
        renderer.internal_notice_block(body),
    ] {
        assert!(block_text(&block).contains(body));
        assert!(
            block
                .content
                .spans()
                .iter()
                .all(|span| span.hyperlink.is_none())
        );
    }
}

/// Custom payload colors must affect literal notification bodies without
/// recoloring their headings or ordinary agent-message prose.
#[test]
fn verbose_notification_payload_styles_are_independent() {
    use tau_cli_term::Color;

    let mut renderer = renderer_for_agent_id_tests();
    renderer.resources.theme = tau_themes::Theme::parse(
        r#"{styles: {
            "system.info": {fg: "green"},
            "system.internal_notice": {fg: "yellow", italic: true},
            "system.notification.payload": {fg: "red"}
        }}"#,
    )
    .expect("custom notification theme")
    .into();
    renderer.presentation.verbose_mode = true;
    renderer.presentation.show_internal_prompts = true;
    let payload = "**literal** `payload`\nlast line";
    for (block, heading_color) in [
        (
            renderer.external_message_block(
                "External `bridge` message",
                &format!("External `bridge` message:\n{payload}"),
                None,
            ),
            Color::Green,
        ),
        (
            renderer.timer_wakeup_block(Some("reminder"), Some(payload), None),
            Color::Yellow,
        ),
    ] {
        assert!(block_text(&block).ends_with(payload));
        let spans = block.content.spans();
        assert!(
            spans
                .iter()
                .any(|span| span.style.fg == Some(heading_color))
        );
        let body = spans.last().expect("payload span");
        assert!(body.text.ends_with(payload));
        assert_eq!(body.style.fg, Some(Color::Red));
        assert!(!body.style.italic);
    }
    let internal = renderer.render_source_aware_prompt_block(
        &tau_proto::PromptSubmissionSource::HarnessInternal,
        payload,
    );
    assert!(
        internal
            .content
            .spans()
            .iter()
            .filter(|span| !span.text.is_empty())
            .any(|span| span.text == payload && span.style.fg == Some(Color::Red))
    );
    let message = renderer.submitted_agent_message_block(
        &agent_message("worker", "manager", "ordinary message"),
        false,
        true,
    );
    assert!(
        message
            .content
            .spans()
            .iter()
            .any(|span| span.text.contains("ordinary message")
                && span.style.fg == Some(Color::Green))
    );
}

/// External message facts use the message marker without changing their
/// already-escaped renderer output.
#[test]
fn external_message_facts_use_the_message_marker() {
    let renderer = renderer_for_agent_id_tests();
    assert_eq!(
        block_text(
            &renderer
                .submitted_message_fact_block("External `bridge-main` message:\nbody".to_owned())
        ),
        "■ External `bridge-main` message:\nbody"
    );
}

/// A qualified remote sender never becomes the selected local endpoint merely
/// because both agents have the same bare routing id.
#[test]
fn selected_inbound_message_matches_endpoints_with_session_scope() {
    let mut renderer = renderer_for_agent_id_tests();
    renderer.selection.displayed_agent_id = Some(agent_id("same"));
    let inbound = received_agent_message("same", Some("remote-session"), "same", "remote body");

    assert_eq!(
        block_text(&renderer.render_agent_message_block(&inbound)),
        "■ Message from remote-session/@same:\nremote body"
    );
}

/// The no-selection overview must retain both independently named routing
/// endpoints because no current agent supplies implicit context.
#[test]
fn overview_messages_show_both_endpoint_task_labels() {
    let mut renderer = renderer_for_agent_id_tests();
    renderer.remember_agent_display_name(&agent_id("worker"), "implementation");
    renderer.remember_agent_display_name(&agent_id("manager"), "coordination");
    renderer.selection.displayed_agent_id = None;
    let message = agent_message("worker", "manager", "preserved body");

    assert_eq!(
        block_text(&renderer.render_agent_message_block(&message)),
        "■ Message from @worker (implementation) to @manager (coordination):\npreserved body"
    );
}

/// Distinct sending sessions can reuse an ID; duplicate projections from the
/// same origin still occupy one overview row.
#[test]
fn overview_deduplicates_messages_by_sending_session() {
    let (_term, handle, vt) = crate::tests::setup(100, 32);
    let mut renderer = EventRenderer::new(
        handle.clone(),
        tau_cli_term::CompletionData::new(),
        crate::tests::cli_test_theme(),
    );
    renderer.handle(&tau_proto::Event::SessionStarted(
        tau_proto::SessionStarted {
            session_id: "local-session".parse().expect("valid session ID"),
            reason: tau_proto::SessionStartReason::Initial,
        },
    ));
    let sent = agent_message("worker", "manager", "local message body");
    let tau_proto::Event::AgentMessageSent(message) = &sent else {
        unreachable!("sent fixture");
    };
    let received = |session, body| {
        let mut event = received_agent_message("worker", session, "manager", body);
        let tau_proto::Event::AgentMessageReceived(received) = &mut event else {
            unreachable!("received fixture");
        };
        received.message_id.clone_from(&message.message_id);
        event
    };
    let peer_a = received(Some("peer-a"), "peer A message body");
    renderer.handle(&peer_a);
    renderer.handle(&peer_a);
    renderer.handle(&received(Some("peer-b"), "peer B message body"));
    renderer.handle(&sent);
    renderer.handle(&received(None, "local message body"));
    handle.redraw_sync();

    let screen = vt.screen_text(100).join("\n");
    for body in [
        "peer A message body",
        "peer B message body",
        "local message body",
    ] {
        assert_eq!(screen.matches(body).count(), 1, "{screen}");
    }
}

/// CLI-origin input is visible in both the overview and recipient transcript.
/// It must never be adopted by the first selected agent.
#[test]
fn cli_message_remains_in_protected_overview_live_and_on_replay() {
    const BODY: &str = "script monitoring canary";
    for replay in [false, true] {
        let (_term, handle, vt) = crate::tests::setup(100, 24);
        let mut renderer = EventRenderer::new(
            handle.clone(),
            tau_cli_term::CompletionData::new(),
            crate::tests::cli_test_theme(),
        );
        let session_id: tau_proto::SessionId = "cli-message-session".parse().expect("valid ID");
        let started = tau_proto::Event::SessionStarted(tau_proto::SessionStarted {
            session_id: session_id.clone(),
            reason: if replay {
                tau_proto::SessionStartReason::Resume
            } else {
                tau_proto::SessionStartReason::Initial
            },
        });
        let mut message = received_agent_message("cli-123", None, "recipient", BODY);
        let tau_proto::Event::AgentMessageReceived(received) = &mut message else {
            unreachable!("received fixture");
        };
        received.cli_origin = Some(tau_proto::CliMessageOrigin::OneWay);
        let other = agent_id("other-agent");
        if replay {
            renderer.set_started_session(false);
            renderer.handle_cold_attach_replay_socket_delivery(
                &started,
                tau_proto::UnixMicros::new(1),
                RendererDeliveryId::new(1),
            );
            renderer.handle_cold_attach_replay_socket_delivery(
                &message,
                tau_proto::UnixMicros::new(2),
                RendererDeliveryId::new(2),
            );
            renderer.handle_attach_agent_selection_socket_delivery(
                &tau_proto::Event::SessionReplayComplete(tau_proto::SessionReplayComplete {
                    main_agent_id: Some(other.clone()),
                    session_id,
                    error: None,
                }),
                &other,
                tau_proto::UnixMicros::new(3),
                RendererDeliveryId::new(3),
            );
        } else {
            renderer.handle_socket_delivery(
                &started,
                tau_proto::UnixMicros::new(1),
                RendererDeliveryId::new(1),
            );
            renderer.handle_socket_delivery(
                &message,
                tau_proto::UnixMicros::new(2),
                RendererDeliveryId::new(2),
            );
            handle.redraw_sync();
            assert!(vt.screen_contains(100, BODY));
            renderer.switch_agent(other.clone());
        }
        assert_eq!(renderer.displayed_agent_id_for_test(), Some(&other));
        handle.redraw_sync();
        assert!(!vt.screen_contains(100, BODY), "replay={replay}");

        renderer.clear_selected_agent();
        handle.redraw_sync();
        assert!(vt.screen_contains(100, BODY), "replay={replay}");

        renderer.switch_agent(agent_id("recipient"));
        handle.redraw_sync();
        assert!(vt.screen_contains(100, BODY), "replay={replay}");
    }
}

/// Structured work-status reports for every reportable state must render their
/// semantic phase and task instead of the empty compatibility message body.
#[test]
fn watch_work_status_renders_all_reportable_states() {
    let mut renderer = renderer_for_agent_id_tests();
    renderer.apply_theme(
        tau_themes::Theme::parse(
            r#"{ styles: {
                "system.info": { fg: "white", bg: "black" },
                "progress.indicator": { bold: true },
                "tool.status.info": { fg: "blue" },
            } }"#,
        )
        .expect("test theme"),
    );
    renderer.remember_agent_display_name(&agent_id("worker"), "implementation");
    renderer.presentation.show_messages = path_tau_config_settings::ShowMessages::None;
    for (phase, label, symbol) in [
        (tau_proto::AgentWorkStatusPhase::Working, "working", "🚀"),
        (tau_proto::AgentWorkStatusPhase::Done, "done", "✅"),
        (tau_proto::AgentWorkStatusPhase::Blocked, "blocked", "⛔️"),
        (tau_proto::AgentWorkStatusPhase::Waiting, "waiting", "⏳"),
    ] {
        let event = tau_proto::Event::AgentMessageReceived(tau_proto::AgentMessageReceived {
            delivery_delay: None,
            peer_address: None,
            intended_recipient: None,
            route_request: None,
            peer_review: None,
            message_id: tau_proto::AgentMessageId::parse(format!("status-{label}"))
                .expect("test identifier must satisfy its grammar"),
            sender_id: agent_id("worker"),
            sender_session_id: None,
            cli_origin: None,
            recipient_id: agent_id("manager"),
            kind: tau_proto::AgentMessageKind::WatchWorkStatus,
            watch_provider_status: None,
            watch_work_status: Some(tau_proto::AgentWatchWorkStatusNotification {
                session_id: "session-1"
                    .parse::<tau_proto::SessionId>()
                    .expect("known-safe SessionId must be valid"),
                subscription_id: "subscription-1".to_owned(),
                status_epoch: tau_proto::AgentWorkStatusEpoch::from_raw(1),
                work_status: tau_proto::WorkStatusSnapshot::new(
                    phase,
                    Some(format!("{label} task")),
                )
                .expect("canonical status"),
                initial: false,
            }),
            watch_long_wait: None,
            watch_lifecycle: None,
            sender_notice: None,
            recipient_notice: None,
            message: "must not render".to_owned().into(),
        });

        let block = renderer.render_agent_message_block(&event);
        assert_eq!(
            block_text(&block),
            format!("▤ Status update from @worker (implementation): {symbol} {label} task")
        );
        let spans = block.content.spans();
        let [heading, phase, title] = &spans[spans.len() - 3..] else {
            unreachable!("status row contains heading, phase, and title");
        };
        assert_eq!(heading.style.fg, Some(tau_cli_term::Color::White));
        assert_eq!(phase.style.fg, Some(tau_cli_term::Color::White));
        assert!(phase.style.bold);
        assert_eq!(title.style.fg, Some(tau_cli_term::Color::Blue));
        assert!(
            [heading, phase, title]
                .iter()
                .all(|span| span.style.bg == Some(tau_cli_term::Color::Black))
        );
    }
}

/// Initial watch snapshots establish the status-row state without creating a
/// pointless transcript notification, while a later explicit report remains
/// visible to the watcher and a missing task retains its fallback text.
#[test]
fn initial_watch_work_status_is_cached_without_a_transcript_notification() {
    let mut renderer = renderer_for_agent_id_tests();
    renderer.session.current_session_id =
        Some(tau_proto::SessionId::parse("session-1").expect("valid session ID"));
    renderer.selection.current_agent_id = Some(agent_id("manager"));
    renderer.selection.displayed_agent_id = Some(agent_id("manager"));
    renderer.handle(&tau_proto::Event::AgentWatchesUpdated(
        tau_proto::AgentWatchesUpdated {
            session_id: tau_proto::SessionId::parse("session-1").expect("valid session ID"),
            watcher_id: agent_id("manager"),
            watched_agent_ids: vec![agent_id("worker")],
            changed_agent_id: Some(agent_id("worker")),
            cause: tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
        },
    ));
    let status_event = |message_id: &str, phase, title, initial| {
        tau_proto::Event::AgentMessageReceived(tau_proto::AgentMessageReceived {
            delivery_delay: None,
            peer_address: None,
            intended_recipient: None,
            route_request: None,
            peer_review: None,
            message_id: tau_proto::AgentMessageId::parse(message_id).expect("valid message ID"),
            sender_id: agent_id("worker"),
            sender_session_id: None,
            cli_origin: None,
            recipient_id: agent_id("manager"),
            kind: tau_proto::AgentMessageKind::WatchWorkStatus,
            watch_provider_status: None,
            watch_work_status: Some(tau_proto::AgentWatchWorkStatusNotification {
                session_id: tau_proto::SessionId::parse("session-1").expect("valid session ID"),
                subscription_id: "subscription-1".to_owned(),
                status_epoch: tau_proto::AgentWorkStatusEpoch::from_raw(1),
                work_status: tau_proto::WorkStatusSnapshot::new(phase, title)
                    .expect("canonical status"),
                initial,
            }),
            watch_long_wait: None,
            watch_lifecycle: None,
            sender_notice: None,
            recipient_notice: None,
            message: String::new().into(),
        })
    };

    renderer.handle_socket_delivery(
        &status_event(
            "initial-status",
            tau_proto::AgentWorkStatusPhase::Unreported,
            None,
            true,
        ),
        tau_proto::UnixMicros::new(1),
        RendererDeliveryId::new(1),
    );
    assert_eq!(renderer.transcript.history.message_history.len(), 0);
    assert_eq!(
        renderer
            .watches
            .watched_agent_work_statuses
            .get("worker")
            .expect("initial snapshot cached")
            .work_status
            .phase(),
        tau_proto::AgentWorkStatusPhase::Unreported
    );

    renderer.handle_socket_delivery(
        &status_event(
            "working-status",
            tau_proto::AgentWorkStatusPhase::Working,
            Some("implementation".to_owned()),
            false,
        ),
        tau_proto::UnixMicros::new(2),
        RendererDeliveryId::new(2),
    );
    assert_eq!(renderer.transcript.history.message_history.len(), 1);
    assert_eq!(
        renderer
            .watches
            .watched_agent_work_statuses
            .get("worker")
            .expect("explicit transition cached")
            .work_status
            .phase(),
        tau_proto::AgentWorkStatusPhase::Working
    );
    assert_eq!(
        block_text(
            &renderer
                .render_agent_message_block(&renderer.transcript.history.message_history[0].event)
        ),
        "▤ Status update from @worker: 🚀 implementation"
    );
    let missing_task = status_event(
        "missing-task-status",
        tau_proto::AgentWorkStatusPhase::Unknown,
        None,
        false,
    );
    assert_eq!(
        block_text(&renderer.render_agent_message_block(&missing_task)),
        "▤ Status update from @worker: ❓ no reported task"
    );
}

/// Provider-work normalizes its model-facing authenticated envelope for
/// terminal display, while a long-wait record uses its typed threshold.
#[test]
fn watch_provider_and_long_wait_statuses_use_intentional_markers() {
    let renderer = renderer_for_agent_id_tests();
    let provider = tau_proto::Event::AgentMessageReceived(tau_proto::AgentMessageReceived {
        delivery_delay: None,
        peer_address: None,
        intended_recipient: None,
        route_request: None,
        peer_review: None,
        message_id: tau_proto::AgentMessageId::parse("provider-live")
            .expect("test identifier must satisfy its grammar"),
        sender_id: agent_id("worker"),
        sender_session_id: None,
        cli_origin: None,
        recipient_id: agent_id("manager"),
        kind: tau_proto::AgentMessageKind::WatchProviderStatus,
        watch_provider_status: Some(tau_proto::AgentWatchProviderStatusNotification {
            session_id: tau_proto::SessionId::parse("session-1").expect("valid session id"),
            subscription_id: "subscription-1".to_owned(),
            turn_generation: tau_proto::AgentOuterTurnGeneration::from_raw(1),
            agent_prompt_id: tau_proto::AgentPromptId::parse("prompt-1").expect("valid prompt id"),
            state: tau_proto::AgentWatchProviderState::Blocked {
                category: tau_proto::AgentWatchProviderCategory::Account,
            },
            initial: false,
        }),
        watch_work_status: None,
        watch_long_wait: None,
        watch_lifecycle: None,
        sender_notice: None,
        recipient_notice: None,
        message: format!(
            "{}Watched agent worker provider status: retrying (unknown, attempt 1, next retry about 11s){}",
            tau_proto::TAU_INTERNAL_OPEN,
            tau_proto::TAU_INTERNAL_CLOSE,
        ).into(),
    });
    let mut initial_provider = provider.clone();
    let tau_proto::Event::AgentMessageReceived(initial_message) = &mut initial_provider else {
        unreachable!("cloned provider event retains its variant");
    };
    initial_message
        .watch_provider_status
        .as_mut()
        .expect("provider event has typed status")
        .initial = true;
    let long_wait = tau_proto::Event::AgentMessageReceived(tau_proto::AgentMessageReceived {
        delivery_delay: None,
        peer_address: None,
        intended_recipient: None,
        route_request: None,
        peer_review: None,
        message_id: tau_proto::AgentMessageId::parse("long-wait")
            .expect("test identifier must satisfy its grammar"),
        sender_id: agent_id("worker"),
        sender_session_id: None,
        cli_origin: None,
        recipient_id: agent_id("manager"),
        kind: tau_proto::AgentMessageKind::WatchLongWait,
        watch_provider_status: None,
        watch_work_status: None,
        watch_long_wait: Some(tau_proto::AgentWatchLongWaitNotification {
            session_id: tau_proto::SessionId::parse("session-1").expect("valid session id"),
            subscription_id: "subscription-1".to_owned(),
            status_epoch: tau_proto::AgentWorkStatusEpoch::from_raw(1),
            threshold_minutes: 5,
        }),
        watch_lifecycle: None,
        sender_notice: None,
        recipient_notice: None,
        message: String::new().into(),
    });

    assert_eq!(
        block_text(&renderer.render_agent_message_block(&provider)),
        "□ Watched agent worker provider status: retrying (unknown, attempt 1, next retry about 11s)"
    );
    assert!(
        renderer
            .render_agent_message_block(&provider)
            .content
            .spans()
            .iter()
            .all(|span| span.style.italic),
        "typed internal-notice provenance must remain visible through its dedicated style"
    );
    assert_eq!(
        block_text(&renderer.render_agent_message_block(&initial_provider)),
        "□ Watched agent worker provider status: retrying (unknown, attempt 1, next retry about 11s)"
    );
    for (body, expected) in [
        (
            "<tau_internal>partial".to_owned(),
            "□ <tau_internal>partial".to_owned(),
        ),
        (
            "legacy &lt;/tau_internal&gt;".to_owned(),
            "□ legacy &lt;/tau_internal&gt;".to_owned(),
        ),
        (
            format!(
                "{}nested {}body{}",
                tau_proto::TAU_INTERNAL_OPEN,
                tau_proto::TAU_INTERNAL_OPEN,
                tau_proto::TAU_INTERNAL_CLOSE,
            ),
            format!(
                "□ {}nested {}body{}",
                tau_proto::TAU_INTERNAL_OPEN,
                tau_proto::TAU_INTERNAL_OPEN,
                tau_proto::TAU_INTERNAL_CLOSE,
            ),
        ),
        (
            format!(
                "{}body{}{}",
                tau_proto::TAU_INTERNAL_OPEN,
                tau_proto::TAU_INTERNAL_CLOSE,
                tau_proto::TAU_INTERNAL_CLOSE,
            ),
            format!(
                "□ {}body{}{}",
                tau_proto::TAU_INTERNAL_OPEN,
                tau_proto::TAU_INTERNAL_CLOSE,
                tau_proto::TAU_INTERNAL_CLOSE,
            ),
        ),
    ] {
        let mut noncanonical = provider.clone();
        let tau_proto::Event::AgentMessageReceived(message) = &mut noncanonical else {
            unreachable!("cloned provider event retains its variant");
        };
        message.message = body.into();
        assert_eq!(
            block_text(&renderer.render_agent_message_block(&noncanonical)),
            expected
        );
    }
    let mut wrong_kind = provider.clone();
    let tau_proto::Event::AgentMessageReceived(message) = &mut wrong_kind else {
        unreachable!("cloned provider event retains its variant");
    };
    message.kind = tau_proto::AgentMessageKind::Message;
    assert_eq!(
        block_text(&renderer.render_agent_message_block(&wrong_kind)),
        format!(
            "■ Message from @worker to @manager:\n{}Watched agent worker provider status: retrying (unknown, attempt 1, next retry about 11s){}",
            tau_proto::TAU_INTERNAL_OPEN,
            tau_proto::TAU_INTERNAL_CLOSE,
        )
    );
    let mut missing_status = provider.clone();
    let tau_proto::Event::AgentMessageReceived(message) = &mut missing_status else {
        unreachable!("cloned provider event retains its variant");
    };
    message.watch_provider_status = None;
    assert_eq!(
        block_text(&renderer.render_agent_message_block(&missing_status)),
        format!(
            "■ Message from @worker to @manager:\n{}Watched agent worker provider status: retrying (unknown, attempt 1, next retry about 11s){}",
            tau_proto::TAU_INTERNAL_OPEN,
            tau_proto::TAU_INTERNAL_CLOSE,
        )
    );
    assert_eq!(
        block_text(&renderer.render_agent_message_block(&long_wait)),
        "▤ @worker has been working for 5 minutes"
    );
}

/// Work-status titles visibly escape bidi controls before entering the trusted
/// one-line status frame.
#[test]
fn watch_work_status_visibly_escapes_structural_unicode() {
    let renderer = renderer_for_agent_id_tests();
    let event = tau_proto::Event::AgentMessageReceived(tau_proto::AgentMessageReceived {
        delivery_delay: None,
        peer_address: None,
        intended_recipient: None,
        route_request: None,
        peer_review: None,
        message_id: tau_proto::AgentMessageId::parse("status-bidi")
            .expect("test identifier must satisfy its grammar"),
        sender_id: agent_id("worker"),
        sender_session_id: None,
        cli_origin: None,
        recipient_id: agent_id("manager"),
        kind: tau_proto::AgentMessageKind::WatchWorkStatus,
        watch_provider_status: None,
        watch_work_status: Some(tau_proto::AgentWatchWorkStatusNotification {
            session_id: "session-1"
                .parse::<tau_proto::SessionId>()
                .expect("known-safe SessionId must be valid"),
            subscription_id: "subscription-1".to_owned(),
            status_epoch: tau_proto::AgentWorkStatusEpoch::from_raw(1),
            work_status: tau_proto::WorkStatusSnapshot::new(
                tau_proto::AgentWorkStatusPhase::Blocked,
                Some("blocked \u{202e} task".to_owned()),
            )
            .expect("canonical work status"),
            initial: false,
        }),
        watch_long_wait: None,
        watch_lifecycle: None,
        sender_notice: None,
        recipient_notice: None,
        message: "must not render".to_owned().into(),
    });

    let text = block_text(&renderer.render_agent_message_block(&event));
    assert!(text.contains(r"blocked \u{202E} task"));
    assert!(!text.contains('\u{202e}'));
    assert!(!text.contains("must not render"));
}

/// Repeated same-session startup is inert, while another session fails closed.
#[test]
fn renderer_keeps_one_immutable_session_binding() {
    let message = agent_message("agent-a", "agent-b", "payload");
    let mut renderer = renderer_for_agent_id_tests();
    renderer.handle(&tau_proto::Event::SessionStarted(
        tau_proto::SessionStarted {
            session_id: "session-a"
                .parse::<tau_proto::SessionId>()
                .expect("known-safe SessionId must be valid"),
            reason: tau_proto::SessionStartReason::Initial,
        },
    ));
    renderer.remember_agent_display_name(&agent_id("agent-b"), "session A worker");
    assert!(
        renderer
            .agent_message_summary(&message)
            .contains("session A worker")
    );
    renderer.handle(&tau_proto::Event::SessionStarted(
        tau_proto::SessionStarted {
            session_id: "session-a".parse().expect("session id"),
            reason: tau_proto::SessionStartReason::Resume,
        },
    ));
    assert!(
        renderer
            .agent_message_summary(&message)
            .contains("session A worker")
    );

    renderer.handle(&tau_proto::Event::SessionStarted(
        tau_proto::SessionStarted {
            session_id: "session-b"
                .parse::<tau_proto::SessionId>()
                .expect("known-safe SessionId must be valid"),
            reason: tau_proto::SessionStartReason::Resume,
        },
    ));
    assert!(renderer.session.session_binding_failed);
    assert_eq!(
        renderer.agent_message_summary(&message),
        "Message from @agent-a to @agent-b"
    );
}

fn tool_call(call_id: &str) -> tau_proto::ContextItem {
    tau_proto::ContextItem::ToolCall(tau_proto::ToolCallItem {
        call_id: call_id.into(),
        name: tau_proto::ToolName::new("read"),
        tool_type: tau_proto::ToolType::Function,
        arguments: tau_proto::CborValue::Null,
        raw_arguments_json: None,
        responses_envelope: None,
    })
}

/// Ctrl-D must stay guarded across the assistant/tool boundary: a
/// provider response that requests tools means the session is still
/// busy even though the provider turn itself has finished.
#[test]
fn agent_activity_stays_busy_until_requested_tools_finish() {
    let mut activity = AgentActivity::default();
    activity.mark_optimistic_submission();
    assert!(activity.is_in_progress());

    activity.start_prompt(
        &"sp1"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
    );
    activity.finish_prompt(
        &"sp1"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
        &[tool_call("call1")],
    );
    assert!(activity.is_in_progress());

    activity.finish_tool(&"call1".into());
    assert!(!activity.is_in_progress());
}

/// Finished provider output must retain each distinct typed tool-call id until
/// its own terminal arrives, rather than collapsing the response into one
/// generic busy flag.
#[test]
fn agent_activity_extracts_distinct_tool_ids_from_finished_output() {
    let mut activity = AgentActivity::default();
    let prompt_id = "sp-distinct-tools"
        .parse::<tau_proto::AgentPromptId>()
        .expect("known-safe AgentPromptId must be valid");
    let first: tau_proto::ToolCallId = "call-first".into();
    let second: tau_proto::ToolCallId = "call-second".into();

    activity.start_prompt(&prompt_id);
    activity.finish_prompt(
        &prompt_id,
        &[tool_call(first.as_str()), tool_call(second.as_str())],
    );
    activity.finish_tool(&first);

    assert!(activity.is_in_progress());

    activity.finish_tool(&second);
    assert!(!activity.is_in_progress());
}

/// Duplicate tool starts and terminals must be idempotent so replayed
/// lifecycle events cannot leave the Ctrl-D guard stuck after the sole call
/// completes.
#[test]
fn agent_activity_tool_lifecycle_is_idempotent() {
    let mut activity = AgentActivity::default();
    let call_id: tau_proto::ToolCallId = "call-idempotent".into();

    activity.start_tool(&call_id);
    activity.start_tool(&call_id);
    activity.finish_tool(&call_id);
    activity.finish_tool(&call_id);

    assert!(!activity.is_in_progress());
}

/// A background placeholder must retain the active tool guard through its
/// foreground terminal, then the real background terminal must remove it.
#[test]
fn agent_activity_background_tool_moves_between_active_lifecycles() {
    let mut activity = AgentActivity::default();
    let call_id: tau_proto::ToolCallId = "call-background".into();

    activity.start_tool(&call_id);
    activity.background_tool(&call_id);
    activity.finish_tool(&call_id);

    assert!(activity.is_in_progress());

    activity.finish_background_tool(&call_id);
    assert!(!activity.is_in_progress());
}

/// Each terminal must remove only its matching typed tool-call id, leaving
/// independently started work active until its own result arrives.
#[test]
fn agent_activity_terminal_removes_only_matching_tool() {
    let mut activity = AgentActivity::default();
    let first: tau_proto::ToolCallId = "call-terminal-first".into();
    let second: tau_proto::ToolCallId = "call-terminal-second".into();

    activity.start_tool(&first);
    activity.start_tool(&second);
    activity.finish_tool(&first);

    assert!(activity.is_in_progress());

    activity.finish_tool(&second);
    assert!(!activity.is_in_progress());
}

/// Resetting activity must discard active and backgrounded typed tool ids so
/// stale replay terminals cannot affect a fresh local lifecycle.
#[test]
fn agent_activity_clear_resets_tool_ids() {
    let mut activity = AgentActivity::default();
    let stale: tau_proto::ToolCallId = "call-stale".into();
    let later: tau_proto::ToolCallId = "call-later".into();

    activity.start_tool(&stale);
    activity.background_tool(&stale);
    activity.clear();

    assert!(!activity.is_in_progress());

    activity.finish_background_tool(&stale);
    activity.start_tool(&later);
    assert!(activity.is_in_progress());

    activity.finish_tool(&later);
    assert!(!activity.is_in_progress());
}

/// Side conversations use the same lifecycle events as the main chat;
/// the Ctrl-D guard must track them before UI filtering hides their
/// transcript details.
#[test]
fn agent_activity_tracks_side_conversation_prompts() {
    let mut activity = AgentActivity::default();
    activity.start_prompt(
        &"side-sp1"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
    );
    assert!(activity.is_in_progress());

    activity.finish_prompt(
        &"side-sp1"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
        &[],
    );
    assert!(!activity.is_in_progress());
}

/// Distinct protocol prompt identities must remain separately active across
/// duplicate lifecycle observations until each prompt receives its own end.
#[test]
fn agent_activity_tracks_distinct_prompt_ids_idempotently() {
    let mut activity = AgentActivity::default();
    let first = "side-first"
        .parse::<tau_proto::AgentPromptId>()
        .expect("known-safe AgentPromptId must be valid");
    let second = "side-second"
        .parse::<tau_proto::AgentPromptId>()
        .expect("known-safe AgentPromptId must be valid");

    activity.start_prompt(&first);
    activity.start_prompt(&first);
    activity.start_prompt(&second);
    activity.finish_prompt(&first, &[]);
    activity.finish_prompt_if_active(&first, &[]);

    assert!(activity.has_active_prompts());
    assert!(activity.is_in_progress());

    activity.finish_prompt(&second, &[]);

    assert!(!activity.has_active_prompts());
    assert!(!activity.is_in_progress());
}

/// Session reset must discard typed prompt identities so a later prompt starts
/// a fresh activity lifetime instead of retaining stale replay state.
#[test]
fn agent_activity_clear_resets_active_prompt_ids() {
    let mut activity = AgentActivity::default();
    let stale_prompt = "stale-prompt"
        .parse::<tau_proto::AgentPromptId>()
        .expect("known-safe AgentPromptId must be valid");
    let later_prompt = "later-prompt"
        .parse::<tau_proto::AgentPromptId>()
        .expect("known-safe AgentPromptId must be valid");

    activity.start_prompt(&stale_prompt);
    activity.clear();

    assert!(!activity.has_active_prompts());
    assert!(!activity.is_in_progress());

    activity.start_prompt(&later_prompt);
    assert!(activity.has_active_prompts());

    activity.finish_prompt_if_active(&stale_prompt, &[]);
    assert!(activity.has_active_prompts());

    activity.finish_prompt(&later_prompt, &[]);
    assert!(!activity.is_in_progress());
}

fn failed_prompt_start(failed: &tau_proto::ProviderAttemptFailed) -> tau_proto::AgentPromptStarted {
    tau_proto::AgentPromptStarted {
        compaction_recall_blob: None,
        agent_prompt_id: failed.agent_prompt_id.clone(),
        agent_id: failed.agent_id.clone(),
        session_id: "s1".parse().expect("session"),
        model: "test/model".parse().expect("model"),
        model_params: None,
        outer_turn_id: None,
        operation: tau_proto::PromptOperation::Inference,
        originator: tau_proto::PromptOriginator::User,
        ctx_id: None,
    }
}

/// Backoff remains busy, but after the exact successor settles neither the
/// Ctrl-D guard nor watch fallback may retain the failed attempt.
#[test]
fn retry_handoff_clears_activity_after_successor_finishes() {
    let mut renderer = renderer_for_agent_id_tests();
    let main = agent_id("main");
    renderer.switch_agent(main.clone());
    let failed = crate::tests::retryable_attempt_failure("ap-failed", "ap-successor");
    let started = failed_prompt_start(&failed);
    let in_progress = renderer.agent_in_progress_state();
    let busy = || in_progress.load(path_std_sync_atomic::Ordering::Relaxed);

    renderer.handle(&tau_proto::Event::AgentPromptStarted(started.clone()));
    renderer.handle(&tau_proto::Event::ProviderAttemptFailed(failed.clone()));
    assert!(busy(), "backoff is still work");
    assert!(renderer.agent_has_active_prompt_for_test(&main));
    // Settle the retry in a detached transcript: the Ctrl-D guard includes
    // off-screen work, not just the currently selected agent.
    renderer.switch_agent(agent_id("other"));
    renderer.handle(&tau_proto::Event::AgentPromptStarted(
        tau_proto::AgentPromptStarted {
            agent_prompt_id: failed.retry.successor_agent_prompt_id.clone(),
            ..started.clone()
        },
    ));
    assert!(busy(), "the successor is still running");
    renderer.handle(&tau_proto::Event::ProviderResponseFinished(
        crate::tests::finished_response("ap-successor", Vec::new()),
    ));
    assert!(!busy());
    assert!(!renderer.agent_has_active_prompt_for_test(&main));

    // Replay has the durable failure and successor start, but has no
    // transient provider receipt tracking the failed ID. The handoff
    // must not dismiss an unrelated optimistic submission in that snapshot.
    let mut replay = renderer_for_agent_id_tests();
    replay.switch_agent(main.clone());
    let replay_event = |renderer: &mut EventRenderer, id, event| {
        renderer.handle_replay_socket_delivery(
            &event,
            tau_proto::UnixMicros::new(id),
            RendererDeliveryId::new(id),
        );
    };
    replay_event(
        &mut replay,
        1,
        tau_proto::Event::AgentPromptStarted(started.clone()),
    );
    replay_event(
        &mut replay,
        2,
        tau_proto::Event::ProviderAttemptFailed(failed.clone()),
    );
    replay
        .transcript
        .status
        .agent_activity
        .mark_optimistic_submission();
    replay_event(
        &mut replay,
        3,
        tau_proto::Event::AgentPromptStarted(tau_proto::AgentPromptStarted {
            agent_prompt_id: failed.retry.successor_agent_prompt_id,
            ..started
        }),
    );
    assert!(replay.transcript.status.agent_activity.is_in_progress());
    assert!(!replay.transcript.status.agent_activity.has_active_prompts());
    assert!(!replay.agent_has_active_prompt_for_test(&main));
}

/// The successor's first fact can be its terminal. In that case the selected
/// watcher must stop showing activity from the failed detached predecessor.
#[test]
fn retry_canceled_before_dispatch_clears_selected_watch_row() {
    let failed = crate::tests::retryable_attempt_failure("ap-failed", "ap-successor");
    let started = failed_prompt_start(&failed);
    let mut continuation = crate::tests::finished_response("ap-successor", Vec::new());
    continuation.output_length_disposition =
        tau_proto::OutputLengthDisposition::ContinuationTerminal {
            outer_turn_id: tau_proto::AgentOuterTurnId::for_prompt(&failed.agent_prompt_id),
            source_agent_prompt_id: "ap-length".parse().expect("source prompt"),
            ordinal: 1,
            outcome: tau_proto::OutputLengthContinuationOutcome::Cancelled,
            outer_turn_finish_owed: false,
        };

    for terminal in [
        tau_proto::Event::AgentPromptTerminated(tau_proto::AgentPromptTerminated {
            agent_id: failed.agent_id.clone(),
            agent_prompt_id: failed.retry.successor_agent_prompt_id.clone(),
            reason: tau_proto::AgentPromptTerminationReason::Canceled,
            originator: tau_proto::PromptOriginator::User,
            automatic_compaction_decision: None,
        }),
        tau_proto::Event::ProviderResponseFinished(continuation),
    ] {
        let (_term, handle, vt) = crate::tests::setup(100, 24);
        let mut renderer = crate::tests::marker_test_renderer(handle.clone());
        let manager = agent_id("manager");
        renderer.switch_agent(manager.clone());
        renderer.handle(&tau_proto::Event::AgentWatchesUpdated(
            tau_proto::AgentWatchesUpdated {
                session_id: started.session_id.clone(),
                watcher_id: manager,
                watched_agent_ids: vec![failed.agent_id.clone()],
                changed_agent_id: Some(failed.agent_id.clone()),
                cause: tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
            },
        ));
        renderer.handle(&tau_proto::Event::AgentPromptStarted(started.clone()));
        renderer.handle(&tau_proto::Event::ProviderAttemptFailed(failed.clone()));
        handle.redraw_sync();
        assert!(vt.screen_contains(100, "@main"));
        assert!(vt.screen_contains(100, "@1"));

        renderer.handle(&terminal);
        handle.redraw_sync();
        assert!(!vt.screen_contains(100, "@main"), "{}", terminal.name());
        assert!(!vt.screen_contains(100, "@1"), "{}", terminal.name());
        assert!(
            !renderer
                .agent_in_progress_state()
                .load(path_std_sync_atomic::Ordering::Relaxed)
        );
    }
}

/// Ensures the real embedded harness tool/continuation event sequence leaves
/// main, global, and watched activity idle when rendered without synthetic
/// prompt cleanup.
#[test]
fn embedded_tool_continuation_trace_renders_fully_idle() {
    let temp = tempfile::TempDir::new().expect("tempdir");
    let state_dir = temp.path().join("state");
    let outcome =
        tau_test_support::run_causal_quota_fixture(&state_dir).expect("causal quota fixture");
    assert_eq!(outcome.interaction.tool_calls.len(), 1);
    assert_eq!(outcome.interaction.tool_results.len(), 1);
    let events = outcome.events;
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, tau_proto::Event::ProviderPromptSubmitted(_)))
            .count(),
        3
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, tau_proto::Event::ProviderResponseFinished(_)))
            .count(),
        2
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, tau_proto::Event::ProviderAttemptFailed(_)))
            .count(),
        1
    );

    let fixture_agent = events
        .iter()
        .find_map(|event| match event {
            tau_proto::Event::ProviderResponseFinished(finished) => Some(finished.agent_id.clone()),
            _ => None,
        })
        .expect("fixture agent");
    let mut renderer = renderer_for_agent_id_tests();
    renderer.session.current_session_id = Some(
        "s1".parse::<tau_proto::SessionId>()
            .expect("known-safe SessionId must be valid"),
    );
    renderer.switch_agent(fixture_agent.clone());
    let mut saw_main_active = false;
    let mut saw_global_active = false;
    for event in &events {
        renderer.handle(event);
        saw_main_active |= renderer.main_agent_is_in_progress_for_test();
        saw_global_active |= renderer
            .agent_in_progress_state()
            .load(path_std_sync_atomic::Ordering::Relaxed);
    }

    let mut watched_renderer = renderer_for_agent_id_tests();
    watched_renderer.session.current_session_id = Some(
        "s1".parse::<tau_proto::SessionId>()
            .expect("known-safe SessionId must be valid"),
    );
    watched_renderer.selection.current_agent_id = Some(agent_id("manager"));
    watched_renderer.handle(&tau_proto::Event::AgentWatchesUpdated(
        tau_proto::AgentWatchesUpdated {
            session_id: "s1"
                .parse::<tau_proto::SessionId>()
                .expect("known-safe SessionId must be valid"),
            watcher_id: agent_id("manager"),
            watched_agent_ids: vec![fixture_agent.clone()],
            changed_agent_id: Some(fixture_agent),
            cause: tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
        },
    ));
    let mut saw_watched_active = false;
    for event in &events {
        watched_renderer.handle(event);
        saw_watched_active |= watched_renderer.active_side_agent_count() == 1;
    }

    assert!(
        saw_main_active,
        "submitted causal prompt must activate main UI"
    );
    assert!(
        saw_global_active,
        "submitted causal prompt must activate global UI"
    );
    assert!(
        saw_watched_active,
        "the same causal prompt must activate watched-agent fallback state"
    );
    assert!(
        !renderer.main_agent_is_in_progress_for_test(),
        "final user terminal must clear effective main-turn activity"
    );
    assert!(
        !renderer
            .agent_in_progress_state()
            .load(std::sync::atomic::Ordering::Relaxed),
        "tool result and continuation terminal must clear global activity"
    );
    assert_eq!(
        watched_renderer.active_side_agent_count(),
        0,
        "the causal terminal must naturally clear watched-agent activity"
    );
}

/// Time message-only samples after visible reasoning, through virtual terminal
/// redraw. Run the optimized test binary with `--ignored --nocapture`.
#[test]
#[ignore = "manual streaming redraw benchmark"]
fn benchmark_message_after_thinking() {
    use tau_proto::ProviderResponseTextDelta::{Message, ReasoningText};

    for lines in [1, 64, 512] {
        let mut samples = Vec::new();
        for run in 0..8 {
            let (_term, handle, vt) = crate::tests::setup(100, 32);
            let mut renderer = EventRenderer::new(
                handle.clone(),
                tau_cli_term::CompletionData::new(),
                crate::tests::cli_test_theme(),
            );
            renderer.presentation.verbose_mode = true;
            renderer.presentation.show_thinking = true;
            renderer.switch_agent(agent_id("main"));
            let event = |delta| {
                tau_proto::Event::ProviderResponseUpdated(tau_proto::ProviderResponseUpdated {
                    agent_prompt_id: tau_proto::AgentPromptId::parse("sp-stream")
                        .expect("prompt id"),
                    agent_id: agent_id("main"),
                    deltas: vec![delta],
                    compaction: None,
                    status: None,
                    response_stats: None,
                    originator: tau_proto::PromptOriginator::User,
                })
            };
            renderer.handle(&event(ReasoningText {
                output_index: 0,
                kind: tau_proto::ReasoningTextKind::Full,
                text: "Inspect **ordering** in `main` and check the result.\n".repeat(lines),
            }));
            handle.redraw_sync();
            assert!(vt.screen_contains(100, "ordering"));
            let message = event(Message {
                output_index: 1,
                text: "some more text. ".to_owned(),
                phase: None,
            });
            let start = Instant::now();
            for _ in 0..96 {
                renderer.handle(&message);
                handle.redraw_sync();
            }
            let elapsed = start.elapsed();
            assert!(vt.screen_contains(100, "ordering"));
            assert_eq!(vt.screen_text(100).join("").matches("some").count(), 96);
            if 0 < run {
                samples.push(elapsed);
            }
        }
        samples.sort();
        eprintln!(
            "{lines} thinking lines: median {:?}/update ({samples:?})",
            samples[3] / 96
        );
    }
}

/// Indexed streaming joins must preserve bucket order, gap semantics, and
/// same-index arrival order while rendering the retained reasoning allocation
/// directly instead of replacing it with a second state copy.
#[test]
fn indexed_stream_join_preserves_order_and_reasoning_ownership() {
    let mut renderer = renderer_for_agent_id_tests();
    let prompt_id =
        tau_proto::AgentPromptId::parse("sp-indexed-ownership").expect("valid prompt id");
    renderer
        .transcript
        .runtime
        .prompts
        .insert(prompt_id.clone(), super::PromptState::default());
    renderer.ensure_live_response_block_for_prompt(&prompt_id);
    let update = |deltas| tau_proto::ProviderResponseUpdated {
        agent_prompt_id: tau_proto::AgentPromptId::parse("sp-indexed-ownership")
            .expect("valid prompt id"),
        agent_id: agent_id("main"),
        deltas,
        compaction: None,
        status: None,
        response_stats: None,
        originator: tau_proto::PromptOriginator::User,
    };

    let first = update(vec![
        tau_proto::ProviderResponseTextDelta::Message {
            output_index: 2,
            text: "late-a".to_owned(),
            phase: None,
        },
        tau_proto::ProviderResponseTextDelta::Message {
            output_index: 0,
            text: "early".to_owned(),
            phase: None,
        },
        tau_proto::ProviderResponseTextDelta::Message {
            output_index: 2,
            text: "-b".to_owned(),
            phase: None,
        },
        tau_proto::ProviderResponseTextDelta::ReasoningText {
            output_index: 3,
            kind: tau_proto::ReasoningTextKind::Full,
            text: "reason-late".to_owned(),
        },
        tau_proto::ProviderResponseTextDelta::ReasoningText {
            output_index: 1,
            kind: tau_proto::ReasoningTextKind::Summary,
            text: "reason-early".to_owned(),
        },
    ]);
    let (response, response_update, thinking_update) = renderer.accumulate_response_update(&first);
    assert_eq!(response, "earlylate-a-b");
    assert_eq!(response_update, super::MarkdownStreamUpdate::Replace);
    assert_eq!(thinking_update, Some(super::MarkdownStreamUpdate::Replace));
    let retained_pointer = renderer
        .transcript
        .runtime
        .prompts
        .get("sp-indexed-ownership")
        .and_then(|state| state.thinking_text.as_ref())
        .expect("joined reasoning")
        .as_ptr();

    renderer.update_live_thinking_block(&prompt_id, super::MarkdownStreamUpdate::Replace);

    let state = renderer
        .transcript
        .runtime
        .prompts
        .get("sp-indexed-ownership")
        .expect("prompt state");
    assert_eq!(
        state.thinking_text.as_deref(),
        Some("reason-earlyreason-late")
    );
    assert_eq!(
        state
            .thinking_text
            .as_ref()
            .expect("joined reasoning")
            .as_ptr(),
        retained_pointer,
        "rendering must borrow the retained joined reasoning allocation"
    );

    let middle = update(vec![
        tau_proto::ProviderResponseTextDelta::Message {
            output_index: 1,
            text: "-middle-".to_owned(),
            phase: None,
        },
        tau_proto::ProviderResponseTextDelta::ReasoningText {
            output_index: 2,
            kind: tau_proto::ReasoningTextKind::Summary,
            text: "-middle-".to_owned(),
        },
    ]);
    let (response, response_update, thinking_update) = renderer.accumulate_response_update(&middle);
    assert_eq!(response, "early-middle-late-a-b");
    assert_eq!(response_update, super::MarkdownStreamUpdate::Replace);
    assert_eq!(thinking_update, Some(super::MarkdownStreamUpdate::Replace));
    assert_eq!(
        renderer
            .transcript
            .runtime
            .prompts
            .get("sp-indexed-ownership")
            .and_then(|state| state.thinking_text.as_deref()),
        Some("reason-early-middle-reason-late")
    );
}

/// Capacity accounting must reject synthetic overflow without allocating and a
/// long 1 KiB chunk sequence must retain only its buckets plus one joined
/// reasoning snapshot at this seam.
#[test]
fn indexed_stream_join_checks_capacity_and_bounds_large_chunk_retention() {
    assert_eq!(
        super::checked_streamed_text_capacity([usize::MAX, 1], false),
        None
    );
    assert_eq!(
        super::checked_streamed_text_capacity([usize::MAX - 2], true),
        None
    );

    let indexed_chunks = (0..64)
        .map(|index| (index, "x".repeat(1024)))
        .collect::<std::collections::BTreeMap<_, _>>();
    let mut capacity_bucket_visits = 0;
    let mut allocation_capacities = Vec::new();
    let mut copied_bucket_visits = 0;
    let mut copied_bytes = 0;
    let joined = super::join_indexed_text_observed(
        indexed_chunks.values().map(String::as_str),
        true,
        |step| match step {
            super::IndexedTextJoinStep::CapacityBucket => capacity_bucket_visits += 1,
            super::IndexedTextJoinStep::Allocation(capacity) => {
                allocation_capacities.push(capacity);
            }
            super::IndexedTextJoinStep::CopyBucket(bytes) => {
                copied_bucket_visits += 1;
                copied_bytes += bytes;
            }
        },
    );
    assert_eq!(capacity_bucket_visits, 64);
    assert_eq!(allocation_capacities, [64 * 1024 + '…'.len_utf8()]);
    assert_eq!(copied_bucket_visits, 64);
    assert_eq!(copied_bytes, 64 * 1024);
    assert_eq!(joined.len(), 64 * 1024 + '…'.len_utf8());

    let mut renderer = renderer_for_agent_id_tests();
    let chunk = "x".repeat(1024);
    let update = tau_proto::ProviderResponseUpdated {
        agent_prompt_id: tau_proto::AgentPromptId::parse("sp-large-join").expect("valid prompt id"),
        agent_id: agent_id("main"),
        deltas: vec![
            tau_proto::ProviderResponseTextDelta::Message {
                output_index: 7,
                text: chunk.clone(),
                phase: None,
            },
            tau_proto::ProviderResponseTextDelta::ReasoningText {
                output_index: 9,
                kind: tau_proto::ReasoningTextKind::Summary,
                text: chunk,
            },
        ],
        compaction: None,
        status: None,
        response_stats: None,
        originator: tau_proto::PromptOriginator::User,
    };
    let mut final_response = String::new();
    for _ in 0..64 {
        (final_response, _, _) = renderer.accumulate_response_update(&update);
    }

    let state = renderer
        .transcript
        .runtime
        .prompts
        .get("sp-large-join")
        .expect("prompt state");
    let expected_len = 64 * 1024;
    assert_eq!(final_response.len(), expected_len);
    assert_eq!(final_response.capacity(), expected_len);
    assert_eq!(state.response_text_by_index.len(), 1);
    assert_eq!(state.response_text_by_index[&7].len(), expected_len);
    assert_eq!(state.thinking_text_by_index.len(), 1);
    assert_eq!(state.thinking_text_by_index[&9].len(), expected_len);
    assert_eq!(
        state
            .thinking_text
            .as_ref()
            .expect("joined reasoning")
            .len(),
        expected_len
    );
}

/// colliding with that agent's renderer state.
#[test]
fn renderer_agent_maps_retain_typed_ids_across_watch_lifecycle_boundaries() {
    fn assert_agent_graph(_: &HashMap<tau_proto::AgentId, Vec<tau_proto::AgentId>>) {}
    fn assert_agent_snapshots(_: &HashMap<tau_proto::AgentId, super::AgentUiState>) {}
    fn assert_agent_names(_: &HashMap<tau_proto::AgentId, String>) {}

    let session_one = tau_proto::SessionId::parse("typed-watch-session").expect("session id");
    let manager = agent_id("manager");
    let worker = agent_id("worker");
    let started = tau_proto::Event::SessionStarted(tau_proto::SessionStarted {
        session_id: session_one.clone(),
        reason: tau_proto::SessionStartReason::Initial,
    });
    let watches = tau_proto::Event::AgentWatchesUpdated(tau_proto::AgentWatchesUpdated {
        session_id: session_one.clone(),
        watcher_id: manager.clone(),
        watched_agent_ids: vec![worker.clone()],
        changed_agent_id: Some(worker.clone()),
        cause: tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
    });
    let colliding_name = tau_proto::Event::AgentDisplayNameSet(tau_proto::AgentDisplayNameSet {
        agent_id: manager.clone(),
        display_name: worker.to_string(),
    });

    let mut live = renderer_for_agent_id_tests();
    live.handle(&started);
    live.switch_agent(manager.clone());
    live.handle(&watches);
    live.handle(&colliding_name);
    live.switch_agent(worker.clone());
    live.switch_agent(manager.clone());

    assert_agent_graph(&live.watches.watched_agents);
    assert_agent_graph(&live.watches.agent_watchers);
    assert_agent_snapshots(&live.selection.agents_ui_state);
    let names = live
        .discovery
        .agent_display_names
        .lock()
        .expect("display names");
    assert_agent_names(&names);
    assert_eq!(
        names.get(&manager).map(String::as_str),
        Some(worker.as_str())
    );
    assert!(!names.contains_key(&worker));
    drop(names);

    let mut replay = renderer_for_agent_id_tests();
    replay.handle(&started);
    replay.switch_agent(manager.clone());
    replay.handle(&watches);
    replay.handle(&colliding_name);
    replay.switch_agent(worker.clone());
    replay.switch_agent(manager.clone());
    assert_eq!(replay.watches.watched_agents, live.watches.watched_agents);
    assert_eq!(replay.watches.agent_watchers, live.watches.agent_watchers);
    assert_eq!(
        replay
            .selection
            .agents_ui_state
            .keys()
            .collect::<HashSet<_>>(),
        live.selection
            .agents_ui_state
            .keys()
            .collect::<HashSet<_>>()
    );

    live.handle(&tau_proto::Event::SessionAgentUnloaded(
        tau_proto::SessionAgentUnloaded {
            session_id: session_one,
            agent_id: worker.clone(),
        },
    ));
    assert!(!live.watches.watched_agents.contains_key(&worker));
    assert!(
        live.watches
            .watched_agents
            .values()
            .all(|targets| !targets.contains(&worker))
    );
}

#[test]
fn shell_finish_after_switch_retires_the_original_row() {
    for (case, overview, scoped) in [
        ("agent to agent", false, false),
        ("overview to agent", true, false),
        ("scoped to hidden agent", false, true),
    ] {
        let (_term, handle, vt) = crate::tests::setup(100, 24);
        let mut renderer = super::EventRenderer::new(
            handle.clone(),
            tau_cli_term::CompletionData::new(),
            crate::tests::cli_test_theme(),
        );
        let owner = agent_id("agent-a");
        renderer.switch_agent(owner.clone());
        if overview {
            // Use the persistent overview rather than initial startup
            // scrollback.
            renderer.clear_selected_agent();
        }
        let start = tau_proto::UiShellCommand {
            session_id: "session-one".parse().expect("session"),
            command_id: "command-one".parse().expect("command"),
            command: "printf result".to_owned(),
            include_in_context: false,
            target_agent_id: scoped.then_some(owner.clone()),
        };
        let generation = vt.frame_generation();
        renderer.handle(&tau_proto::Event::UiShellCommand(start.clone()));
        let generation = vt.wait_for_frame_containing_after(generation, "running");
        renderer.switch_agent(agent_id("agent-b"));
        vt.wait_for_frame_containing_after(generation, "Write a message to @agent-b");
        let generation = vt.frame_generation();
        renderer.handle(&tau_proto::Event::ShellCommandFinished(
            tau_proto::ShellCommandFinished {
                session_id: start.session_id,
                command_id: start.command_id.clone(),
                command: start.command,
                target_agent_id: start.target_agent_id,
                include_in_context: false,
                output: "unique-output".to_owned(),
                exit_code: Some(0),
                cancelled: false,
            },
        ));
        if !scoped {
            let visible = vt.wait_for_frame_after(generation).join("\n");
            assert!(
                visible.contains("Write a message to @agent-b"),
                "{case}: {visible}"
            );
            assert!(!visible.contains("running"), "{case}: {visible}");
            assert_eq!(
                visible.matches("unique-output").count(),
                1,
                "{case}: {visible}"
            );
        }
        let generation = vt.frame_generation();
        if overview {
            renderer.clear_selected_agent();
        } else {
            renderer.switch_agent(owner);
        }
        let placeholder = if overview {
            "Overview — select an agent"
        } else {
            "Write a message to @agent-a"
        };
        let generation = vt.wait_for_frame_containing_after(generation, placeholder);
        let restored = vt.wait_for_frame_after(generation - 1).join("\n");
        assert!(!restored.contains("running"), "{case}: {restored}");
        assert_eq!(
            restored.matches("unique-output").count(),
            usize::from(scoped),
            "{case}: {restored}"
        );
        assert!(
            !renderer
                .transcript
                .runtime
                .shell_blocks
                .contains_key(&start.command_id)
        );
    }
}

/// unknown events without sharing generic tool correlations.
#[test]
fn shell_ownership_uses_typed_protocol_ids_across_renderer_lifecycles() {
    let agent_a = agent_id("agent-a");
    let agent_b = agent_id("agent-b");
    let command_one =
        tau_proto::ShellCommandId::parse("shell-one").expect("valid shell command id");
    let command_two =
        tau_proto::ShellCommandId::parse("shell-two").expect("valid shell command id");
    let unknown_command =
        tau_proto::ShellCommandId::parse("shell-unknown").expect("valid shell command id");
    let session_id = tau_proto::SessionId::parse("session-one").expect("valid session id");
    let shell_start = |command_id: tau_proto::ShellCommandId, agent_id: tau_proto::AgentId| {
        tau_proto::Event::UiShellCommand(tau_proto::UiShellCommand {
            session_id: session_id.clone(),
            command_id,
            command: "printf shell-output".to_owned(),
            include_in_context: true,
            target_agent_id: Some(agent_id),
        })
    };
    let shell_output = |command_id: tau_proto::ShellCommandId| {
        tau_proto::Event::ShellCommandProgress(tau_proto::ShellCommandProgress {
            command_id,
            stream: tau_proto::ShellStream::Stdout,
            chunk: "shell-output".to_owned(),
            target_agent_id: None,
        })
    };
    let shell_terminal =
        |command_id: tau_proto::ShellCommandId, exit_code: Option<i32>, cancelled: bool| {
            tau_proto::Event::ShellCommandFinished(tau_proto::ShellCommandFinished {
                command_id,
                session_id: session_id.clone(),
                command: "printf shell-output".to_owned(),
                include_in_context: true,
                target_agent_id: None,
                output: "shell-output".to_owned(),
                exit_code,
                cancelled,
            })
        };
    let tool_collision: tau_proto::ToolCallId = "shell-one".into();
    let tool_start = tau_proto::Event::ToolStarted(tau_proto::ToolStarted {
        model_visible_name: None,
        parent_call_id: None,
        invocation_policy: tau_proto::ToolInvocationPolicy::default(),
        call_id: tool_collision.clone(),
        tool_name: tau_proto::ToolName::new("generic"),
        arguments: tau_proto::CborValue::Null,
        agent_id: agent_a.clone(),
        originator: tau_proto::PromptOriginator::User,
    });
    let tool_progress = tau_proto::Event::ToolProgress(tau_proto::ToolProgress {
        call_id: tool_collision,
        tool_name: tau_proto::ToolName::new("generic"),
        message: None,
        progress: None,
        display: None,
    });

    let first_start = shell_start(command_one.clone(), agent_a.clone());
    let second_start = shell_start(command_two.clone(), agent_b.clone());
    let replacement_start = shell_start(command_one.clone(), agent_b.clone());
    let first_output = shell_output(command_one.clone());
    let failed_terminal = shell_terminal(command_one.clone(), Some(1), false);
    let cancelled_terminal = shell_terminal(command_two.clone(), None, true);
    let late_terminal = shell_terminal(command_one.clone(), Some(0), false);
    let unknown_output = shell_output(unknown_command.clone());
    let unknown_terminal = shell_terminal(unknown_command.clone(), None, true);

    let mut live = renderer_for_agent_id_tests();
    live.switch_agent(agent_a.clone());
    live.handle(&first_start);
    live.switch_agent(agent_b.clone());
    live.handle(&second_start);
    assert_eq!(
        live.agent_id_for_event_for_test(&first_output),
        Some(agent_a.clone()),
        "the hidden first shell command stays with agent A after selecting agent B"
    );

    live.handle(&replacement_start);
    assert_eq!(
        live.agent_id_for_event_for_test(&first_output),
        Some(agent_b.clone()),
        "a later shell start replaces its typed owner for later output"
    );
    live.handle(&tool_start);
    assert_eq!(
        live.agent_id_for_event_for_test(&first_output),
        Some(agent_b.clone()),
        "a generic tool with the same display text cannot replace shell ownership"
    );
    assert_eq!(
        live.agent_id_for_event_for_test(&tool_progress),
        Some(agent_a.clone()),
        "the generic tool retains its separate typed owner"
    );

    let mut cold_replay = renderer_for_agent_id_tests();
    for event in [
        first_start.clone(),
        second_start.clone(),
        replacement_start.clone(),
        first_output.clone(),
    ] {
        cold_replay.handle(&event);
    }
    assert_eq!(
        cold_replay.event_owners.shell_agents, live.event_owners.shell_agents,
        "cold replay preserves the live typed shell ownership winners"
    );

    for renderer in [&mut live, &mut cold_replay] {
        assert_eq!(
            renderer.agent_id_for_event_for_test(&failed_terminal),
            Some(agent_b.clone()),
            "output and failure terminals route through the retained replacement owner"
        );
        renderer.handle(&failed_terminal);
        assert!(
            !renderer
                .event_owners
                .shell_agents
                .contains_key(&command_one),
            "a shell terminal consumes only its typed shell owner"
        );
    }
    assert_eq!(
        live.agent_id_for_event_for_test(&late_terminal),
        None,
        "a late shell terminal has no owner after the original terminal consumed it"
    );
    live.handle(&late_terminal);
    assert!(
        !live.event_owners.shell_agents.contains_key(&command_one),
        "a late terminal must not synthesize a new shell owner"
    );

    assert_eq!(
        live.agent_id_for_event_for_test(&cancelled_terminal),
        Some(agent_b.clone()),
        "a cancelled terminal retains the second command's typed owner"
    );
    live.handle(&cancelled_terminal);
    assert!(
        !live.event_owners.shell_agents.contains_key(&command_two),
        "a cancelled terminal removes its typed shell owner"
    );
    assert_eq!(
        live.agent_id_for_event_for_test(&unknown_output),
        None,
        "unknown shell output has no owner and cannot invent one"
    );
    live.handle(&unknown_output);
    live.handle(&unknown_terminal);
    assert!(
        !live
            .event_owners
            .shell_agents
            .contains_key(&unknown_command),
        "unknown shell events must not synthesize a typed owner"
    );

    live.handle(&first_start);
}

/// unknown prompt fallback without rebuilding IDs from text.
#[test]
fn prompt_ownership_uses_typed_protocol_ids_across_renderer_lifecycles() {
    let agent_a = agent_id("agent-a");
    let agent_b = agent_id("agent-b");
    let prompt_one = tau_proto::AgentPromptId::parse("prompt-one").expect("valid prompt id");
    let prompt_two = tau_proto::AgentPromptId::parse("prompt-two").expect("valid prompt id");
    let unknown_prompt =
        tau_proto::AgentPromptId::parse("prompt-unknown").expect("valid prompt id");
    let prompt_started = |agent_prompt_id: tau_proto::AgentPromptId,
                          agent_id: tau_proto::AgentId| {
        tau_proto::Event::AgentPromptStarted(tau_proto::AgentPromptStarted {
            compaction_recall_blob: None,
            agent_prompt_id,
            agent_id,
            session_id: tau_proto::SessionId::parse("session-one").expect("valid session id"),
            model: "test/model".parse().expect("valid model id"),
            model_params: Some(tau_proto::ModelParams::default()),
            outer_turn_id: None,
            operation: tau_proto::PromptOperation::Inference,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: None,
        })
    };
    let response_update = |agent_prompt_id: tau_proto::AgentPromptId,
                           agent_id: tau_proto::AgentId| {
        tau_proto::Event::ProviderResponseUpdated(tau_proto::ProviderResponseUpdated {
            agent_prompt_id,
            agent_id,
            deltas: Vec::new(),
            compaction: None,
            status: None,
            response_stats: None,
            originator: tau_proto::PromptOriginator::User,
        })
    };
    let prompt_terminated = |agent_prompt_id: tau_proto::AgentPromptId,
                             agent_id: tau_proto::AgentId| {
        tau_proto::Event::AgentPromptTerminated(tau_proto::AgentPromptTerminated {
            agent_id,
            agent_prompt_id,
            reason: tau_proto::AgentPromptTerminationReason::Stale,
            originator: tau_proto::PromptOriginator::User,
            automatic_compaction_decision: None,
        })
    };

    let first_start = prompt_started(prompt_one.clone(), agent_a.clone());
    let second_start = prompt_started(prompt_two.clone(), agent_b.clone());
    let replacement_start = prompt_started(prompt_one.clone(), agent_b.clone());
    let late_terminal = prompt_terminated(prompt_one.clone(), agent_b.clone());
    let stale_update = response_update(prompt_one.clone(), agent_a.clone());
    let unknown_submission =
        tau_proto::Event::ProviderPromptSubmitted(tau_proto::ProviderPromptSubmitted {
            agent_prompt_id: unknown_prompt.clone(),
            originator: tau_proto::PromptOriginator::User,
        });

    let mut live = renderer_for_agent_id_tests();
    live.switch_agent(agent_a.clone());
    live.handle(&first_start);
    assert!(
        live.transcript.runtime.prompts.contains_key(&prompt_one),
        "the production start path keys transcript state by the protocol prompt id"
    );
    assert!(
        live.watches
            .active_agent_prompts
            .get(agent_a.as_str())
            .is_some_and(|prompts| prompts.contains(&prompt_one)),
        "the production start path keeps the typed id in the activity guard"
    );
    live.switch_agent(agent_b.clone());
    live.handle(&second_start);
    assert_eq!(
        live.agent_id_for_event_for_test(&tau_proto::Event::ProviderPromptSubmitted(
            tau_proto::ProviderPromptSubmitted {
                agent_prompt_id: prompt_one.clone(),
                originator: tau_proto::PromptOriginator::User,
            },
        )),
        Some(agent_a.clone()),
        "the hidden first prompt stays with agent A after selecting agent B"
    );

    live.handle(&replacement_start);
    live.handle(&stale_update);
    assert_eq!(
        live.event_owners.prompt_agents.get(&prompt_one),
        Some(&agent_b),
        "the later typed lifecycle fact keeps the existing replacement winner"
    );
    assert_eq!(
        live.agent_id_for_event_for_test(&stale_update),
        Some(agent_b.clone()),
        "a no-content update cannot steal the replacement owner's transcript"
    );

    live.handle(&late_terminal);
    assert!(
        !live.transcript.runtime.prompts.contains_key(&prompt_one)
            && live.watches.terminal_agent_prompts.contains(&prompt_one),
        "the production terminal path atomically retires typed runtime state and guards resurrection"
    );
    assert_eq!(
        live.agent_id_for_event_for_test(&late_terminal),
        Some(agent_b.clone()),
        "a late terminal still routes through its retained typed owner"
    );
    assert_eq!(
        live.agent_id_for_event_for_test(&unknown_submission),
        Some(agent_b.clone()),
        "an unknown typed prompt retains the existing user-originator fallback"
    );
    live.handle(&unknown_submission);
    assert!(
        !live
            .event_owners
            .prompt_agents
            .contains_key(&unknown_prompt),
        "unknown prompt routing must not synthesize a string or ownership record"
    );

    let mut cold_replay = renderer_for_agent_id_tests();
    for event in [
        first_start.clone(),
        second_start.clone(),
        replacement_start.clone(),
        late_terminal.clone(),
    ] {
        cold_replay.handle(&event);
    }
    assert_eq!(
        cold_replay.event_owners.prompt_agents, live.event_owners.prompt_agents,
        "cold replay preserves the live typed ownership winners"
    );
    assert_eq!(
        cold_replay.watches.terminal_agent_prompts, live.watches.terminal_agent_prompts,
        "cold replay preserves the live typed terminal guards"
    );
}

/// events without rebuilding IDs from presentation text.
#[test]
fn tool_ownership_uses_typed_protocol_ids_across_live_lifecycles() {
    let agent_a = agent_id("agent-a");
    let agent_b = agent_id("agent-b");
    let call_one: tau_proto::ToolCallId = "call-one".into();
    let call_two: tau_proto::ToolCallId = "call-two".into();
    let unknown_call: tau_proto::ToolCallId = "call-unknown".into();
    let tool_started = |call_id: tau_proto::ToolCallId, agent_id: tau_proto::AgentId| {
        tau_proto::Event::ToolStarted(tau_proto::ToolStarted {
            model_visible_name: None,
            parent_call_id: None,
            invocation_policy: tau_proto::ToolInvocationPolicy::default(),
            call_id,
            tool_name: tau_proto::ToolName::new("generic"),
            arguments: tau_proto::CborValue::Null,
            agent_id,
            originator: tau_proto::PromptOriginator::User,
        })
    };
    let provider_finished = |agent_id: tau_proto::AgentId, call_id: tau_proto::ToolCallId| {
        tau_proto::Event::ProviderResponseFinished(tau_proto::ProviderResponseFinished {
            dispatch_to_first_semantic_us: None,
            compaction_input_bytes: None,
            error_category: None,
            automatic_compaction_decision: None,
            estimated_api_cost_rates: None,
            estimated_api_cost_increment: None,
            agent_prompt_id: tau_proto::AgentPromptId::parse("tool-owner-prompt")
                .expect("valid prompt id"),
            agent_id,
            output_items: vec![tool_call(call_id.as_str())],
            stop_reason: tau_proto::ProviderStopReason::ToolCalls,
            error: None,
            failure_kind: None,
            context_limit_telemetry: None,
            interrupted_retry: false,
            accepted_trailer_text: Vec::new(),
            full_tool_call_displays: Vec::new(),
            streamed_tool_items: Vec::new(),
            final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
            recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
            output_length_disposition: tau_proto::OutputLengthDisposition::None,
            originator: tau_proto::PromptOriginator::User,
            usage: None,
            compaction_original_input_tokens: None,
            compaction_output_tokens: None,
            backend: None,
            provider_attempt: Default::default(),
            provider_response_id: None,
            ws_pool_delta: None,
        })
    };
    let foreground_terminal = |call_id: tau_proto::ToolCallId| {
        tau_proto::Event::ToolResultDisplay(tau_proto::ToolResultDisplay {
            call_id,
            tool_name: tau_proto::ToolName::new("generic"),
            tool_type: tau_proto::ToolType::Function,
            kind: tau_proto::ToolResultKind::Final,
            display: None,
            originator: tau_proto::PromptOriginator::User,
        })
    };
    let background_terminal = |call_id: tau_proto::ToolCallId| {
        tau_proto::Event::ToolBackgroundResultDisplay(tau_proto::ToolBackgroundResultDisplay {
            call_id,
            tool_name: tau_proto::ToolName::new("generic"),
            tool_type: tau_proto::ToolType::Function,
            display: None,
            originator: tau_proto::PromptOriginator::User,
        })
    };
    let tool_progress = |call_id: tau_proto::ToolCallId| {
        tau_proto::Event::ToolProgress(tau_proto::ToolProgress {
            call_id,
            tool_name: tau_proto::ToolName::new("generic"),
            message: None,
            progress: None,
            display: None,
        })
    };
    let tool_error = |call_id: tau_proto::ToolCallId| {
        tau_proto::Event::ToolError(tau_proto::ToolError {
            captured_output: None,
            presentation: Default::default(),
            call_id,
            tool_name: tau_proto::ToolName::new("generic"),
            tool_type: tau_proto::ToolType::Function,
            message: "failed".to_owned(),
            details: None,
            display: None,
            originator: tau_proto::PromptOriginator::User,
        })
    };
    let tool_cancelled = |call_id: tau_proto::ToolCallId| {
        tau_proto::Event::ToolCancelled(tau_proto::ToolCancelled {
            output: None,
            captured_output: None,
            presentation: Default::default(),
            call_id,
            tool_name: tau_proto::ToolName::new("generic"),
            tool_type: tau_proto::ToolType::Function,
            display: None,
        })
    };

    let first_start = tool_started(call_one.clone(), agent_a.clone());
    let second_start = tool_started(call_two.clone(), agent_b.clone());
    let duplicate_start = tool_started(call_one.clone(), agent_b.clone());
    let replacement = provider_finished(agent_b.clone(), call_one.clone());
    let foreground = foreground_terminal(call_one.clone());
    let background = background_terminal(call_one.clone());
    let error = tool_error(call_two.clone());
    let late_cancel = tool_cancelled(call_one.clone());
    let unknown_terminal = foreground_terminal(unknown_call.clone());
    let first_progress = tool_progress(call_one.clone());
    let unknown_progress = tool_progress(unknown_call.clone());

    let mut live = renderer_for_agent_id_tests();
    live.switch_agent(agent_a.clone());
    live.handle(&first_start);
    live.switch_agent(agent_b.clone());
    live.handle(&second_start);
    assert_eq!(
        live.agent_id_for_event_for_test(&first_progress),
        Some(agent_a.clone()),
        "the hidden first tool stays with agent A after selecting agent B"
    );

    live.handle(&duplicate_start);
    assert_eq!(
        live.agent_id_for_event_for_test(&first_progress),
        Some(agent_a.clone()),
        "a duplicate start retains the original typed owner for later progress"
    );

    live.handle(&replacement);
    assert_eq!(
        live.agent_id_for_event_for_test(&first_progress),
        Some(agent_b.clone()),
        "provider output replaces later progress ownership with its typed transcript owner"
    );
    for terminal in [&foreground, &background, &late_cancel] {
        assert_eq!(
            live.agent_id_for_event_for_test(terminal),
            Some(agent_b.clone()),
            "every foreground, background, and late terminal keeps the replacement owner"
        );
        live.handle(terminal);
    }
    assert_eq!(
        live.agent_id_for_event_for_test(&error),
        Some(agent_b.clone()),
        "a generic tool error routes through its typed owner"
    );
    live.handle(&error);
    assert_eq!(
        live.agent_id_for_event_for_test(&unknown_terminal),
        Some(agent_b.clone()),
        "an unknown tool retains the existing user-originator fallback"
    );
    live.handle(&unknown_terminal);
    assert!(
        live.agent_id_for_event_for_test(&unknown_progress)
            .is_none(),
        "unknown tool routing must not synthesize an ownership record"
    );
}
/// Optional backend counts remain unknown until canonical success and never
/// invent a count for an attached UI that missed transient activity.
#[test]
fn compaction_count_formatting_preserves_unknowns() {
    for (current, total, success, expected) in [
        (None, None, true, None),
        (Some(2), None, false, Some("2/?")),
        (Some(2), None, true, Some("2/2")),
        (None, Some(5), false, Some("?/5")),
        (Some(2), Some(5), false, Some("2/5")),
    ] {
        let text = super::CompactionProgress { current, total }.label(success);
        assert_eq!(text.as_deref(), expected);
    }
}

#[test]
fn timer_wakeup_ctx_keeps_generation_and_deadline_out_of_timer_id() {
    for tail in [
        "1.0123456789abcdef0123456789abcdef",
        "2.0123456789abcdef0123456789abcdef.130000000",
    ] {
        assert_eq!(
            super::prompt_projection::timer_wakeup_ctx(Some(&format!("timer:wake:{tail}"))),
            Some(("wake", tail))
        );
    }
}

/// Only the live requester can edit. Switching away and back invalidates
/// even a reply for the same visible agent.
#[test]
fn queued_recall_checks_attachment_epoch_and_replay() {
    let (term, handle, _input) = Term::new_virtual(
        80,
        24,
        "> ",
        Box::new(std::io::sink()),
        tau_cli_term::CursorShape::Bar,
    );
    let mut renderer = crate::tests::marker_test_renderer(handle.clone());
    let selected = renderer.current_agent_state();
    renderer.switch_agent(agent_id("main"));
    let request = || {
        selected
            .lock()
            .expect("selection")
            .recall_request("s1".parse().expect("session"))
            .expect("selected")
    };
    let recalled = |request: tau_proto::UiRecallQueuedPrompt, text: &str| {
        tau_proto::Event::AgentPromptRecalled(tau_proto::AgentPromptRecalled {
            recall_intent: request.recall_intent,
            agent_id: agent_id("main"),
            text: text.into(),
        })
    };
    handle.set_buffer("draft".into(), 5);
    renderer.handle_cold_attach_replay_socket_delivery(
        &recalled(request(), "replay"),
        tau_proto::UnixMicros::now(),
        RendererDeliveryId::new(1),
    );
    assert_eq!(handle.get_buffer(), "draft");
    let stale = request();
    renderer.switch_agent(agent_id("other"));
    renderer.handle(&recalled(stale.clone(), "detached"));
    assert_eq!(handle.get_buffer(), "draft");
    assert!(matches!(
        term.get_next_event().expect("history notice"),
        tau_cli_term_raw::Event::Notice(_)
    ));
    renderer.switch_agent(agent_id("main"));
    renderer.handle(&recalled(stale, "stale"));
    assert_eq!(handle.get_buffer(), "draft");
    assert!(matches!(
        term.get_next_event().expect("history notice"),
        tau_cli_term_raw::Event::Notice(_)
    ));
    term.trigger_history_step(-1);
    assert_eq!(handle.get_buffer(), "stale");
    let drafts = path_std_sync::Arc::new((
        path_std_sync::Mutex::new(DraftSlot {
            send_content: true,
            ..Default::default()
        }),
        path_std_sync::Condvar::new(),
    ));
    renderer.set_draft_retargeter(
        drafts.clone(),
        path_std_sync::Arc::new(path_std_sync::Mutex::new("s1".parse().expect("session"))),
    );
    renderer.handle(&recalled(request(), "mine"));
    assert_eq!(handle.get_buffer(), "mine");
    assert_eq!(selected.lock().expect("intent").editable_draft(), "mine");
    let slot = drafts.0.lock().expect("draft slot");
    let (_, draft) = slot.pending.as_ref().expect("queued recall");
    assert_eq!(draft.target_agent_id, Some(agent_id("main")));
    assert_eq!(draft.text.as_deref(), Some("mine"));
}

/// An initial prompt recall settles the creator's pending failure recovery
/// without restoring foreign input or removing the preceding queued user.
#[test]
fn foreign_queued_recall_settles_creator_once() {
    let (_term, handle, vt) = crate::tests::setup(100, 24);
    let mut renderer = crate::tests::marker_test_renderer(handle.clone());
    renderer.switch_agent(agent_id("main"));
    let selected = renderer.current_agent_state();
    *selected.lock().expect("selection") = SelectionIntent::test_viewing_with_initial_prompt(
        4,
        agent_id("main"),
        "ctx".into(),
        "create".into(),
        "initial".into(),
        0,
    );
    for text in ["older", "initial"] {
        renderer.handle(&tau_proto::Event::AgentPromptQueued(
            tau_proto::AgentPromptQueued {
                agent_id: agent_id("main"),
                text: text.into(),
                message_class: tau_proto::PromptMessageClass::User,
                retain_on_user_cancel: false,
            },
        ));
    }
    renderer.handle(&tau_proto::Event::AgentPromptFailed(
        tau_proto::AgentPromptFailed {
            recalled: true,
            agent_id: agent_id("main"),
            request_id: "create".into(),
            ctx_id: "ctx".into(),
            stage: tau_proto::AgentPromptFailureStage::Canceled,
            message: "recalled".into(),
        },
    ));
    assert!(
        !selected
            .lock()
            .expect("selection")
            .has_pending_initial_prompt()
    );
    assert_eq!(handle.get_buffer(), "");
    renderer.handle(&tau_proto::Event::AgentPromptRecalled(
        tau_proto::AgentPromptRecalled {
            recall_intent: Some(tau_proto::RecallIntent {
                attachment: [1; 16],
                epoch: 4,
            }),
            agent_id: agent_id("main"),
            text: "initial".into(),
        },
    ));
    handle.redraw_sync();
    assert_eq!(handle.get_buffer(), "");
    assert!(vt.screen_contains(100, "older (queued)"));
    assert!(!vt.screen_contains(100, "initial (queued)"));
}
