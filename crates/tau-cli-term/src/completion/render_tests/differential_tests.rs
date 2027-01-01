//! Compare the live incremental screen with a cold render after each mutation.
//! No history: even after resizing, the entire visible grid must agree.
use std::io::{self, Write};

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use tau_cli_term_raw::{CursorShape, Event, RawEvent, Term, TermHandle};

use super::*;

#[derive(Clone)]
struct Display(Arc<Mutex<vt100::Parser>>);

impl Write for Display {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().expect("display lock").process(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Display {
    fn new(cols: u16, rows: u16) -> Self {
        Self(Arc::new(Mutex::new(vt100::Parser::new(rows, cols, 0))))
    }

    fn screen(&self, handle: &TermHandle) -> vt100::Screen {
        handle.redraw_sync();
        self.0.lock().expect("display lock").screen().clone()
    }
}

fn draw(handle: &TermHandle, theme: &Theme, menu: &CompletionView, draft: &str) {
    let text = menu.selected.map_or(draft, |i| &menu.candidates[i].label);
    handle.set_buffer(text.to_owned(), text.len());
    let id = crate::COMPLETION_MENU_BLOCK_ID;
    if menu.candidates.is_empty() {
        handle.remove_block(id);
    } else {
        let (cols, rows, _) = handle.completion_layout();
        let block = render_menu_block(menu, theme, cols, rows);
        handle.push_suggestions(id);
        handle.set_completion_block(id, block, cols, None);
    }
}

fn compare(actual: &vt100::Screen, fresh: &vt100::Screen, seed: u64, step: usize) {
    let (rows, cols) = fresh.size();
    let context = format!("seed {seed}, step {step}, {cols}x{rows}");
    assert_eq!(
        actual.cursor_position(),
        fresh.cursor_position(),
        "{context}"
    );
    assert_eq!(actual.hide_cursor(), fresh.hide_cursor(), "{context}");
    for y in 0..rows {
        for x in 0..cols {
            assert_eq!(
                actual.cell(y, x),
                fresh.cell(y, x),
                "{context} cell {x},{y}\nlive: {:?}\nfresh: {:?}",
                actual.contents(),
                fresh.contents()
            );
        }
    }
}

fn campaign(seed: u64, steps: usize) {
    let theme = Theme::builtin_dpc();
    let mut rng = StdRng::seed_from_u64(seed);
    let (mut cols, mut rows) = (40, 14);
    let live = Display::new(cols, rows);
    let (term, handle, input) = Term::new_virtual(
        cols.into(),
        rows.into(),
        "> ",
        Box::new(live.clone()),
        CursorShape::Bar,
    );
    let mut menu = view(12, None);
    for (i, candidate) in menu.candidates.iter_mut().enumerate() {
        candidate.label = format!(
            ":{i}{}",
            ["a", "界界", "e\u{301}", "long-long-label"][i % 4]
        );
        candidate.description = "details 界".to_owned();
    }
    let all = menu.candidates.clone();
    let mut draft = ":";
    for step in 0..steps {
        handle.with_redraw_suppressed(|| {
            match rng.gen_range(0..8) {
                0 => {
                    cols = rng.gen_range(2..=48);
                    rows = rng.gen_range(5..=20);
                    live.0
                        .lock()
                        .expect("display lock")
                        .screen_mut()
                        .set_size(rows, cols);
                    input
                        .send(RawEvent::Resize(cols, rows))
                        .expect("send resize");
                    assert!(matches!(term.get_next_event(), Ok(Event::Resize { .. })));
                }
                1 => {
                    menu.candidates.clear();
                    menu.selected = None;
                }
                2 | 3 => {
                    let count = rng.gen_range(1..=all.len());
                    menu.candidates = all[..count].to_vec();
                    menu.selected = None;
                }
                4 => {
                    draft = if draft == ":" { ":界\nwrap me" } else { ":" };
                    menu.selected = None;
                }
                _ if !menu.candidates.is_empty() => {
                    menu.selected = Some(rng.gen_range(0..menu.candidates.len()));
                }
                _ => {}
            }
            draw(&handle, &theme, &menu, draft);
        });
        let actual = live.screen(&handle);
        let cold = Display::new(cols, rows);
        let (_fresh, other, _) = Term::new_virtual(
            cols.into(),
            rows.into(),
            "> ",
            Box::new(cold.clone()),
            CursorShape::Bar,
        );
        draw(&other, &theme, &menu, draft);
        compare(&actual, &cold.screen(&other), seed, step);
    }
}

#[test]
fn incremental_completion_matches_fresh() {
    for seed in 0..4 {
        campaign(seed, 64);
    }
}

/// Longer local run: cargo nextest run -p dpc-tau-cli-term --run-ignored only
/// differential
#[test]
#[ignore = "extended rendering campaign"]
fn extended_incremental_completion_matches_fresh() {
    for seed in 0..32 {
        campaign(seed, 256);
    }
}
