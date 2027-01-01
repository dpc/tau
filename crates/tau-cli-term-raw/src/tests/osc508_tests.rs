use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};

use super::*;

fn latest(output: &str) -> Value {
    let body = output
        .rsplit_once("\x1b]508;t=update:f=1;")
        .expect("tree")
        .1;
    let encoded = body.split_once("\x1b\\").expect("terminator").0;
    serde_json::from_slice(&STANDARD.decode(encoded).expect("base64")).expect("JSON")
}

/// Exercise the input owner, both redraw paths, clipping, and cache
/// invalidation.
#[test]
fn osc508_virtual_menu() {
    let output = SharedBuffer::new();
    let (term, handle, tx) =
        Term::new_virtual(12, 6, "> ", Box::new(output.clone()), CursorShape::Bar);
    let flush = || {
        handle.redraw_sync();
        String::from_utf8(output.drain_bytes()).expect("terminal output")
    };
    let input = |event| {
        tx.send(event).expect("send control");
        tx.send(RawEvent::Resize(12, 6)).expect("wake");
        assert!(matches!(term.get_next_event(), Ok(Event::Resize { .. })));
        flush()
    };
    let id = BlockId(90);
    let menu = |selected| {
        handle.set_completion_block(
            id,
            StyledBlock::from("  界!\n  x\ty"),
            12,
            Some(
                ["界!", "x\ty"]
                    .into_iter()
                    .enumerate()
                    .map(|(index, label)| CompletionOption {
                        index,
                        label: label.to_owned(),
                        column: 2,
                        width: 3,
                        selected: index == selected,
                    })
                    .collect(),
            ),
        );
    };
    handle.push_suggestions(id);
    menu(0);
    assert!(!handle.completion_layout().2);
    assert!(!input(RawEvent::AccessibilityMode(true)).contains("2508"));
    assert!(!input(RawEvent::Accessibility(vec![2])).contains("]508;"));
    handle.lock().terminal.accessibility = Some(Box::default());
    assert!(flush().contains("\x1b[?2508$p\x1b[c"));
    assert!(input(RawEvent::AccessibilityMode(true)).contains("\x1b[?2508h"));
    input(RawEvent::PrimaryDeviceAttributes);
    assert!(!input(RawEvent::Accessibility(vec![1, 1, 4, 256, 2000, 4])).contains("]508;"));
    menu(0);
    let first = latest(&input(RawEvent::Accessibility(vec![2])));
    assert_eq!(first["region"], json!({"rows":3,"cursor":0}));
    assert_eq!(first["focus"], 3);
    assert_eq!(first["nodes"][0]["label"], "界!");
    assert_eq!(first["nodes"][0]["bounds"], json!([2, 1, 3, 1]));
    assert!(!flush().contains("]508;"));
    let resync = latest(&input(RawEvent::Accessibility(vec![2, 1])));
    assert_eq!(resync["nodes"], first["nodes"]);
    assert_ne!(resync["seq"], first["seq"]);
    input(RawEvent::Accessibility(vec![3]));
    menu(1);
    assert!(!flush().contains("]508;"));
    let moved = latest(&input(RawEvent::Accessibility(vec![2])));
    assert_eq!(moved["focus"], 4);
    assert_eq!(moved["nodes"][1]["label"], "x y");
    assert_eq!(moved["nodes"][0]["selected"], false);

    tx.send(RawEvent::Resize(12, 2)).expect("clip");
    assert!(matches!(term.get_next_event(), Ok(Event::Resize { .. })));
    let clipped = flush();
    let (_, suffix) = clipped.split_once("界!").expect("paint before update");
    assert!(
        suffix
            .split_once("\x1b[?2026l")
            .expect("end repaint")
            .0
            .contains("]508;")
    );
    let tree = latest(&clipped);
    assert_eq!(tree["region"]["rows"], 2);
    assert_eq!(tree["focus"], 1);
    assert_eq!(tree["nodes"][1]["children"], json!([3]));
    handle.remove_block(id);
    let closed = latest(&flush());
    assert_eq!(closed["nodes"].as_array().expect("nodes").len(), 1);
    assert_eq!(closed["nodes"][0]["children"], json!([]));
}

/// A tall menu with JSON escaping must reassemble losslessly under
/// minimum capabilities, including the optional newer session key.
#[test]
fn osc508_chunked_menu() {
    let output = SharedBuffer::new();
    let (term, handle, tx) =
        Term::new_virtual(100, 200, "> ", Box::new(output.clone()), CursorShape::Bar);
    handle.lock().terminal.accessibility = Some(Box::default());
    handle.redraw_sync();
    let input = |event| {
        tx.send(event).expect("send control");
        tx.send(RawEvent::Resize(100, 200)).expect("wake");
        assert!(matches!(term.get_next_event(), Ok(Event::Resize { .. })));
        handle.redraw_sync();
        String::from_utf8(output.drain_bytes()).expect("terminal output")
    };
    input(RawEvent::AccessibilityMode(true));
    input(RawEvent::PrimaryDeviceAttributes);
    input(RawEvent::Accessibility(vec![
        1, 1, 4, 256, 2000, 4, 1, 20, 65535,
    ]));
    let label = "\"".repeat(80);
    handle.push_suggestions(BlockId(7));
    handle.set_completion_block(
        BlockId(7),
        StyledBlock::from(vec![label.as_str(); 60].join("\n")),
        100,
        Some(
            (0..60)
                .map(|index| CompletionOption {
                    index,
                    label: label.clone(),
                    column: 0,
                    width: 80,
                    selected: index == 59,
                })
                .collect(),
        ),
    );
    let pass = input(RawEvent::Accessibility(vec![2]));
    let chunks: Vec<_> = pass
        .split("\x1b]508;")
        .skip(1)
        .map(|body| body.split_once("\x1b\\").expect("terminator").0)
        .collect();
    assert!(chunks.len() > 1);
    let mut encoded = String::new();
    for (n, chunk) in chunks.iter().enumerate() {
        assert!(chunk.len() + 8 <= 4096);
        let (header, data) = chunk.split_once(';').expect("payload");
        let more = if n + 1 == chunks.len() { "" } else { ":m=1" };
        assert_eq!(header, format!("t=update:f=1:k=1.20.65535:i=1:n={n}{more}"));
        encoded.push_str(data);
    }
    let tree: Value =
        serde_json::from_slice(&STANDARD.decode(encoded).expect("base64")).expect("tree");
    assert_eq!(tree["focus"], 62);
    assert_eq!(tree["nodes"][59]["label"], label);
}
