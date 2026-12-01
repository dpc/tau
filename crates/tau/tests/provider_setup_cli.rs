//! Offline CLI coverage for provider setup's persistence boundary.

mod support;

use support::isolated_tau_command;

/// Provider maintenance must resolve its instance against the same standalone
/// harness configuration as startup, without consulting broken discovery.
#[test]
fn provider_list_selects_instance_from_explicit_harness_file() {
    let root = tempfile::tempdir().expect("isolated provider setup root");
    let work = root.path().join("work");
    let config = work.join("portable");
    std::fs::create_dir_all(&config).expect("create discovered config directory");
    std::fs::write(config.join("harness.yaml"), "bad yaml: [").expect("write broken discovery");
    std::fs::write(
        work.join("standalone.yaml"),
        "extensions:\n  custom-provider:\n    suffix: [component, ext-provider-builtin]\n    role: provider\n",
    )
    .expect("write explicit config");

    for (ambient, cli) in [
        ("standalone.yaml", &[][..]),
        (
            "missing.yaml",
            &["--harness-config-file", "standalone.yaml"][..],
        ),
    ] {
        let output = isolated_tau_command(env!("CARGO_BIN_EXE_tau"), root.path())
            .env("TAU_HARNESS_CONFIG_DIR", "portable")
            .env("TAU_HARNESS_CONFIG_FILE", ambient)
            .args(cli)
            .args(["provider", "--", "--extension", "custom-provider", "list"])
            .output()
            .expect("list instance providers");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let output = isolated_tau_command(env!("CARGO_BIN_EXE_tau"), root.path())
        .env("TAU_HARNESS_CONFIG_FILE", "missing.yaml")
        .args(["provider", "help"])
        .output()
        .expect("show provider help");
    assert!(output.status.success(), "{:?}", output.stderr);
}

/// ChatGPT plan sign-in must reject stdout-only setup before prompting or
/// retaining credentials: unlike an API-key profile, its issued registration
/// needs persistent storage even when later model selection is canceled.
#[test]
fn chatgpt_plan_add_rejects_stdout_without_creating_registration() {
    let root = tempfile::tempdir().expect("isolated provider setup root");
    let output = isolated_tau_command(env!("CARGO_BIN_EXE_tau"), root.path())
        .args([
            "provider",
            "add",
            "chatgpt-plan",
            "--config",
            "--output",
            "-",
        ])
        .output()
        .expect("run provider setup without a terminal or credentials");

    assert!(!output.status.success(), "stdout-only sign-in must fail");
    let stderr = String::from_utf8(output.stderr).expect("UTF-8 setup error");
    assert!(
        stderr.contains("ChatGPT plan sign-in requires a persistent --state or --config profile")
            && stderr.contains("--output - is unsupported"),
        "reject the unsupported target before attempting interactive sign-in: {stderr}"
    );
    assert!(
        output.stdout.is_empty(),
        "rejected sign-in must not emit a deployable provider profile"
    );
    for path in [
        ".config/tau/providers",
        ".state/tau/providers",
        ".state/tau/secrets",
        ".state/tau/ext",
    ] {
        assert!(
            !root.path().join(path).exists(),
            "rejected sign-in must not create {path}"
        );
    }
}
