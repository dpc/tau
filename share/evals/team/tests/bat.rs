// Compare the replay prefix on a continuation, not the original escape.
#[test]
fn wrapped_attributes() {
    for (style, replay) in [
        ("1;31;4:3", "\x1b[31m\x1b[1m\x1b[4m"),
        ("1;4;4:0", "\x1b[1m"),
        ("1;777:0:4", "\x1b[1m"),
        ("38:5:88;48:2::7:8:9", "\x1b[38;5;88m\x1b[48;2;7;8;9m"),
        ("48:5:99;38:2:1:2:3", "\x1b[38;2;1;2;3m\x1b[48;5;99m"),
        ("38:2:0:7:8:9", "\x1b[38;2;7;8;9m"),
        ("31;4:3;0;1", "\x1b[1m"),
        ("1;;31", "\x1b[31m"),
    ] {
        let result = assert_cmd::Command::new(assert_cmd::cargo::cargo_bin!("bat"))
            .args([
                "--no-config",
                "--paging=never",
                "--color=never",
                "--terminal-width=20",
                "--wrap=character",
                "--decorations=always",
                "--style=plain",
            ])
            .write_stdin(format!("\x1b[{style}m01234567890123456789xyz\n"))
            .assert()
            .success();
        let text = std::str::from_utf8(&result.get_output().stdout).unwrap();
        assert_eq!(
            text.split_once('\n').unwrap().1,
            format!("{replay}xyz\n"),
            "{style}"
        );
    }
}
