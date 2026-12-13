use std::{io, sync as path_std_sync};

use super::*;
use crate::{KeyEvent, KeyModifiers, RawEvent, TermHandle, TerminalOptions, layout_tail};

fn terminal(width: usize) -> (Term, TermHandle, path_std_sync::mpsc::Sender<RawEvent>) {
    Term::new_virtual_with_options(
        width,
        24,
        "> ",
        Box::new(io::sink()),
        TerminalOptions {
            helix_dpc: true,
            ..TerminalOptions::default()
        },
    )
}

fn key(ch: char) -> KeyEvent {
    match ch {
        '\x1b' => KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        '↔' => KeyEvent::new(KeyCode::Char(';'), KeyModifiers::ALT),
        _ => KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
    }
}

fn type_keys(term: &Term, keys: &str) {
    for ch in keys.chars() {
        term.handle_key(key(ch)).expect("key");
    }
}

// A bracket is the anchor and | is the head. Verify grapheme alignment
// even at intermediate edges, before any subsequent operator runs.
fn marked(handle: &TermHandle) -> String {
    let st = handle.lock();
    let editor = &st.editor;
    let head = editor.cursor;
    let anchor = editor.modal.anchor;
    let mut text = editor.buffer.clone();
    for pos in [head, anchor] {
        assert_eq!(clamp_cursor_to_grapheme_boundary(&text, pos), pos);
    }
    if head < anchor {
        text.insert(anchor, ']');
    }
    text.insert(head, '|');
    if anchor < head {
        text.insert(anchor, '[');
    }
    format!("{}{text}", editor.mode_marker())
}

#[test]
fn runtime_editing_mode_preserves_draft_and_discards_modal_commands() {
    let (term, handle, _tx) = terminal(32);
    handle.set_helix_dpc(false);
    type_keys(&term, "abc");
    handle.set_helix_dpc(true);
    assert_eq!(marked(&handle), "I abc|");
    type_keys(&term, "\x1b2hf");
    assert_eq!(marked(&handle), "N a|bc]");
    handle.set_helix_dpc(false);
    assert_eq!(marked(&handle), "a|bc");
    type_keys(&term, "z");
    handle.set_helix_dpc(true);
    type_keys(&term, "\x1bd");
    assert_eq!(marked(&handle), "N az|c");
}

#[test]
fn runtime_editing_mode_cannot_yank_a_draft_protected_in_nonmodal_mode() {
    let (term, handle, _tx) = terminal(32);
    handle.set_prompt_register_policy(|text| !text.starts_with(':'));
    handle.set_helix_dpc(false);
    type_keys(&term, ":secret");
    // Remove only the command prefix without leaving the draft.
    term.handle_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE))
        .expect("home");
    term.handle_key(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE))
        .expect("delete");
    assert_eq!(handle.get_buffer(), "secret");
    handle.set_helix_dpc(true);
    type_keys(&term, "\x1b%ygg;p");
    assert_eq!(handle.get_buffer(), "secret");
}

#[test]
fn modal_directional_ranges_follow_the_beam() {
    let (term, handle, _tx) = terminal(32);
    for (initial, steps) in [
        (
            "|abcde",
            vec![
                ("2l", "N [ab|cde"),
                ("v", "S ab|cde"),
                ("l", "S ab[c|de"),
                ("l", "S ab[cd|e"),
                ("\x1b", "N ab[cd|e"),
                ("a", "I abcd|e"),
                ("\x1b", "N abcd|e"),
            ],
        ),
        (
            "abcd|",
            vec![
                ("2h", "N ab|cd]"),
                ("v", "S ab|cd"),
                ("hhv", "N |ab]cd"),
                ("i", "I |abcd"),
                ("\x1b", "N |abcd"),
            ],
        ),
        (
            "a|bc",
            vec![("vlhh", "S |a]bc"), ("↔", "S [a|bc"), (";", "S a|bc")],
        ),
        (
            "|one two",
            vec![
                ("ll", "N o[n|e two"),
                ("gg;wd", "N |two"),
                ("u", "N one |two"),
                ("U", "N |two"),
            ],
        ),
        ("|one two", vec![("ed", "N | two")]),
        (
            "|foo_bar... baz",
            vec![
                ("w", "N [foo_bar|... baz"),
                ("w", "N foo_bar[... |baz"),
                ("B", "N |foo_bar... ]baz"),
                ("E", "N [foo_bar...| baz"),
                ("b", "N foo_bar|...] baz"),
            ],
        ),
        (
            "|abac",
            vec![
                ("2fa", "N [aba|c"),
                ("Ta", "N a|ba]c"),
                ("tc", "N a[ba|c"),
                ("Fa", "N ab|a]c"),
            ],
        ),
        (
            "|  a\r\nb\n",
            vec![
                ("gs", "N [  |a\r\nb\n"),
                ("gl", "N   [a|\r\nb\n"),
                ("ge", "N   a\r\n|b\n"),
                ("1gg", "N |  a\r\nb\n"),
                ("99999gg", "N   a\r\n|b\n"),
                ("1gg", "N |  a\r\nb\n"),
                ("xc", "I |\r\nb\n"),
            ],
        ),
        (
            "|a\nb",
            vec![("2ggx", "N a\n[b|"), ("d", "N a\n|"), ("c", "N a\n|")],
        ),
        (
            "|a\nb",
            vec![("xyp", "N a\n[a\n|b"), ("%d", "N |"), ("crQ", "N |")],
        ),
        (
            "e\u{301}界👩‍💻|",
            vec![
                ("2hyp", "N e\u{301}|界👩‍💻]界👩‍💻"),
                ("r好", "N e\u{301}|好好]界👩‍💻"),
                ("d", "N e\u{301}|界👩‍💻"),
                ("d", "N e\u{301}|👩‍💻"),
                ("d", "N e\u{301}|"),
            ],
        ),
        (
            "|e\u{301}\r\n界",
            vec![("d", "N |\r\n界"), ("d", "N |界"), ("rZ", "N |Z")],
        ),
        ("|abc", vec![("ljd", "N a|c")]),
        ("|a\nb\nc", vec![("2gglhxx", "N a\n[b\nc|")]),
        (
            "|   ",
            vec![("lgs", "N [ |  "), ("I", "I |   "), ("\x1bA", "I    |")],
        ),
        ("|\u{301}", vec![("iab", "I a\u{301}b|")]),
        ("a|x", vec![("lr\u{301}", "N [a\u{301}|")]),
        ("🇺|x🇸", vec![("d", "N |🇺🇸"), ("iX", "I X|🇺🇸")]),
    ] {
        handle.set_buffer(String::new(), 0);
        handle.set_buffer(initial.replace('|', ""), initial.find('|').expect("head"));
        type_keys(&term, "\x1b");
        for (keys, expected) in steps {
            for ch in keys.chars() {
                term.handle_key(key(ch)).expect("key");
                let _ = marked(&handle);
            }
            assert_eq!(marked(&handle), expected, "{initial:?} + {keys:?}");
        }
    }
}

#[test]
fn modal_wrapped_rows_and_half_open_highlights() {
    let (term, handle, tx) = terminal(8);
    handle.set_buffer("abcdefghijkL".into(), 0);
    type_keys(&term, "\x1bj");
    assert_eq!(marked(&handle), "N abcdefgh|ijkL");
    type_keys(&term, "vjl");
    let tail = layout_tail(&handle.lock(), 0);
    assert_eq!((tail.cursor_row, tail.cursor_col), (2, 0));
    let highlight: String = tail
        .lines
        .iter()
        .flat_map(|row| row.iter())
        .filter(|cell| cell.style.underline)
        .map(|cell| cell.ch)
        .collect();
    assert_eq!(highlight, "S ijkL");
    tx.send(RawEvent::Resize(5, 24)).expect("resize");
    assert!(matches!(
        term.get_next_event().expect("resized"),
        Event::Resize { .. }
    ));
    let tail = layout_tail(&handle.lock(), 0);
    assert_eq!((tail.cursor_row, tail.cursor_col), (3, 1));
    type_keys(&term, "\x1bd");
    assert_eq!(marked(&handle), "N abcdefgh|");
}

#[test]
fn modal_paste_ownership_and_external_replacements_clear_stale_ranges() {
    let (term, handle, tx) = terminal(24);
    handle.set_buffer("word".into(), 4);
    type_keys(&term, "\x1b2hr");
    tx.send(RawEvent::Paste("dd".into())).expect("paste");
    assert!(matches!(
        term.get_next_event().expect("literal"),
        Event::BufferChanged
    ));
    assert_eq!(marked(&handle), "N wodd|rd");
    handle.enable_paste_uploads(1);
    tx.send(RawEvent::Paste("large".into())).expect("paste");
    let Event::PasteUpload { id, .. } = term.get_next_event().expect("upload") else {
        panic!("upload")
    };
    for ch in "%di".chars() {
        tx.send(RawEvent::Key(key(ch))).expect("frozen");
    }
    tx.send(RawEvent::PasteUploadFinished {
        id,
        result: Ok("REF".into()),
    })
    .expect("reference");
    assert!(matches!(
        term.get_next_event().expect("insert"),
        Event::BufferChanged
    ));
    assert_eq!(marked(&handle), "N woddREF|rd");
    type_keys(&term, "%f");
    handle.set_buffer_preserving_undo("🐋a".into(), 0);
    type_keys(&term, "d");
    assert_eq!(marked(&handle), "N |a");
    term.trigger_submit_or_accept_completion();
    handle.set_buffer("long".into(), 4);
    type_keys(&term, "\x1b%r");
    term.trigger_history_step(-1);
    type_keys(&term, "d");
    assert_eq!(marked(&handle), "N a|");
    type_keys(&term, "hd");
    assert_eq!(marked(&handle), "N |");
}

#[test]
fn modal_newline_selection_at_exact_prefix_wrap() {
    let (term, handle, _tx) = terminal(4);
    handle.set_buffer("\nabc".into(), 0);
    type_keys(&term, "\x1bl");
    let selected = layout_tail(&handle.lock(), 0);
    assert!(selected.lines[0][2].style.underline);
    type_keys(&term, ";l");
    let tail = layout_tail(&handle.lock(), 0);
    assert_eq!((tail.cursor_row, tail.cursor_col), (1, 1));
    assert_eq!(tail.lines[1][0].ch, 'a');
    type_keys(&term, ";");
    assert!(!layout_tail(&handle.lock(), 0).lines[0][2].style.underline);
}

#[test]
fn modal_marker_stays_visible_after_scrolling_and_wide_prefix_wrap() {
    let (term, handle, _tx) = terminal(4);
    handle.set_left_prompt("abc🐋 ");
    handle.set_buffer("\na".into(), 2);
    let tail = layout_tail(&handle.lock(), 0);
    assert_eq!((tail.cursor_row, tail.cursor_col), (3, 1));
    assert_eq!(tail.lines[3][0].ch, 'a');
    handle.set_buffer("a\n".repeat(20) + "cd", 39);
    type_keys(&term, "\x1bl");
    let selected = layout_tail(&handle.lock(), 0);
    assert_eq!(selected.lines[0][0].ch, 'N');
    assert!(selected.lines[0][0].style.underline);
    type_keys(&term, ";");
    assert!(!layout_tail(&handle.lock(), 0).lines[0][0].style.underline);
}
