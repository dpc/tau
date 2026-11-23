use std::process::Command;

use crossterm::QueueableCommand;
use crossterm::style::{SetBackgroundColor, SetForegroundColor};
use tau_themes::Theme;

use super::{convert_color, resolve};

const COLOR_LOWERING_CHILD: &str = "TAU_CLI_TERM_COLOR_LOWERING_CHILD";
const COLOR_LOWERING_SENTINEL: &str = "tau-cli-term color lowering verified";
const COLOR_LOWERING_TEST: &str = "resolve::tests::theme_colors_emit_ansi_sequences";

/// Checks named, indexed and RGB escape encoding even when the parent process
/// sets `NO_COLOR`.
#[test]
fn theme_colors_emit_ansi_sequences() {
    if std::env::var_os(COLOR_LOWERING_CHILD).is_none() {
        let output = Command::new(std::env::current_exe().expect("test executable path"))
            .args(["--exact", COLOR_LOWERING_TEST, "--nocapture"])
            .env(COLOR_LOWERING_CHILD, "1")
            .env_remove("NO_COLOR")
            .output()
            .expect("color-lowering child runs");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stderr.contains(COLOR_LOWERING_SENTINEL),
            "color-lowering child failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            stderr
        );
        return;
    }

    let mut output = Vec::new();
    output
        .queue(SetForegroundColor(convert_color(tau_themes::Color::White)))
        .expect("bright-white color emits");
    assert_eq!(output, b"\x1b[38;5;15m");

    output.clear();
    output
        .queue(SetForegroundColor(convert_color(tau_themes::Color::Grey)))
        .expect("ordinary-white color emits");
    assert_eq!(output, b"\x1b[38;5;7m");

    let theme = Theme::parse(
        r##"{ styles: { sample: { fg: "ansi256:75", bg: "ansi256:236" }, rgb: { fg: "#5fafff" } } }"##,
    )
    .expect("valid theme");
    let style = resolve(&theme, "sample");
    output.clear();
    output
        .queue(SetForegroundColor(style.fg.expect("indexed foreground")))
        .expect("indexed foreground emits")
        .queue(SetBackgroundColor(style.bg.expect("indexed background")))
        .expect("indexed background emits");
    assert_eq!(output, b"\x1b[38;5;75m\x1b[48;5;236m");

    output.clear();
    output
        .queue(SetForegroundColor(
            resolve(&theme, "rgb").fg.expect("RGB foreground"),
        ))
        .expect("RGB foreground emits");
    assert_eq!(output, b"\x1b[38;2;95;175;255m");
    eprintln!("{COLOR_LOWERING_SENTINEL}");
}
