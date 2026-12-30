//! Exercise the binary's argument handling with an isolated runtime directory.

use std::process::Command;

#[test]
fn dev_send_does_not_reinterpret_config_like_prompt_words() {
    let runtime = tempfile::tempdir().expect("empty runtime dir");
    for word in [
        "--harness-config=session_retention_days=3",
        "--harness-config=example",
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_tau-cli"))
            .arg("--harness-runtime-dir")
            .arg(runtime.path())
            .args(["dev", "send", "fixture-session", "explain", word])
            .output()
            .expect("run CLI");
        assert!(!output.status.success());
        let stderr = String::from_utf8(output.stderr).expect("UTF-8 diagnostic");
        assert!(
            stderr.contains("no running daemon for session `fixture-session`"),
            "{stderr}"
        );
    }

    let output = Command::new(env!("CARGO_BIN_EXE_tau-cli"))
        .arg("--harness-runtime-dir")
        .arg(runtime.path())
        .args([
            "--harness-config=session_retention_days=3",
            "dev",
            "send",
            "fixture-session",
            "explain",
        ])
        .output()
        .expect("run CLI with real root override");
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).expect("UTF-8 diagnostic");
    assert!(
        stderr.contains("starting a new harness instance"),
        "{stderr}"
    );
}
