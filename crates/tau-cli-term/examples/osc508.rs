//! Deterministic completion PTY for `osc508.ts`; no harness or provider.

use tau_cli_term::{CommandCompletion, Event, HighTerm, TerminalOptions};
use tau_themes::Theme;

fn main() -> std::io::Result<()> {
    let (mut term, _handle, _data) = HighTerm::new(
        "> ",
        vec![
            CommandCompletion::new(":alpha", "First"),
            CommandCompletion::new(":beta", "Second"),
            CommandCompletion::new(":zulu-long-command", "界"),
        ],
        Theme::builtin_dpc(),
        [],
        TerminalOptions::default(),
    )?;
    while !matches!(term.get_next_event()?, Event::Eof) {}
    term.prepare_interactive_exit()
}
