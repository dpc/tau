//! Real CLI/component coverage for the declaration-only no-state boundary.

use std::path::Path;
use std::process::{Command, Output};

/// Launch without ambient Tau settings, credentials or daemon discovery inputs.
fn inspect(root: &Path, extension: &str) -> Output {
    inspect_with_args(
        root,
        &["--disable-extensions-all", "--enable-extension", extension],
    )
}

/// Run declaration inspection using explicit ordered config options.
fn inspect_with_args(root: &Path, args: &[&str]) -> Output {
    inspection_command(root)
        .args(args)
        .args(["dev", "preview-declarations"])
        .output()
        .expect("run declaration CLI")
}

/// Isolates declaration tests from the developer's Tau settings.
fn inspection_command(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_tau"));
    command
        .env_clear()
        .envs(tau_test_support::llvm_profile_environment())
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("XDG_RUNTIME_DIR", root.join("runtime"))
        .current_dir(root);
    command
}

/// The deployment launcher sees the complete inner argv after a profile clears
/// one instance's prefix and leaves another in place.
#[cfg(unix)]
#[test]
fn declaration_cli_keeps_outer_prefix_across_instance_prefix_overrides() {
    let root = tempfile::tempdir().expect("tempdir");
    let config = root.path().join("config/tau");
    std::fs::create_dir_all(&config).expect("config root");
    let marker = root.path().join("launch log");
    let prefix = serde_json::json!([
        "/bin/sh",
        "-c",
        r#"printf '%s|%s\n' "$2" "$3" >> "$1"; shift; exec "$@""#,
        "outer",
        marker,
    ]);
    std::fs::write(
        config.join("harness.yaml"),
        format!(
            r#"
extension_filesystem_isolation: external
extension_outer_prefix: {prefix}
extensions:
  std-utils:
    prefix: ["/bin/sh", "-c", "exit 97"]
  wrapped:
    suffix: ["component", "ext-utils"]
    tool_prefix: wrapped
    prefix: ["/bin/sh", "-c", '[ "$0" = "inner argv with spaces" ] && exec "$@"', "inner argv with spaces"]
profiles:
  clear-inner:
    extensions:
      std-utils:
        prefix: []
"#
        ),
    )
    .expect("write harness configuration");
    let output = inspect_with_args(
        root.path(),
        &[
            "--profile",
            "clear-inner",
            "--disable-extensions-all",
            "--enable-extension",
            "std-utils",
            "--enable-extension",
            "wrapped",
        ],
    );
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).expect("JSON inventory");
    let extensions = value["extensions"].as_array().expect("extensions");
    assert_eq!(extensions.len(), 2);
    assert!(
        extensions
            .iter()
            .all(|extension| extension["outcome"] == "complete_declarations")
    );
    assert_eq!(
        std::fs::read_to_string(&marker).expect("one log entry per launch"),
        format!("{}|component\n/bin/sh|-c\n", env!("CARGO_BIN_EXE_tau")),
    );

    std::fs::remove_file(&marker).expect("clear launch log");
    let missing = format!(
        "--harness-config=extension_outer_prefix={}",
        serde_json::json!([root.path().join("missing launcher")]),
    );
    let output = inspect_with_args(
        root.path(),
        &[
            "--profile",
            "clear-inner",
            &missing,
            "--disable-extensions-all",
            "--enable-extension",
            "std-utils",
        ],
    );
    assert!(!output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).expect("JSON inventory");
    assert_eq!(value["extensions"][0]["outcome"], "unavailable");
    assert!(!marker.exists());
    assert!(!root.path().join("state").exists());
}

/// The representative configured tool branch emits groups/fragments without
/// creating state, runtime discovery metadata, timers or papercut storage.
#[test]
fn declaration_cli_inspects_utils_without_state_or_agent_context() {
    let root = tempfile::tempdir().expect("tempdir");
    let config = root.path().join("config/tau");
    std::fs::create_dir_all(&config).expect("config root");
    std::fs::write(
        config.join("harness.yaml"),
        "extensions:\n  std-utils:\n    tool_prefix: work\n    config:\n      papercut:\n        enable: true\n",
    )
    .expect("utility config");
    std::fs::write(root.path().join("AGENTS.md"), "CONTEXT_DISCOVERY_CANARY")
        .expect("context canary");
    let output = inspect(root.path(), "std-utils");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).expect("JSON inventory");
    assert_eq!(value["runtime_unverified"], true);
    assert_eq!(value["extensions"][0]["outcome"], "complete_declarations");
    let tools = value["extensions"][0]["inventory"]["tools"]
        .as_array()
        .expect("tools");
    assert_eq!(tools.len(), 4);
    assert_eq!(tools[3]["tool"]["name"], "work_read_audio");
    assert_eq!(tools[0]["tool"]["name"], "work_timer");
    assert_eq!(tools[1]["tool"]["name"], "work_read_image");
    assert_eq!(tools[1]["tool"]["model_visible_name"], "work_view_image");
    assert_eq!(tools[1]["tool"]["parameters"]["required"][0], "key");
    assert_eq!(tools[2]["tool"]["name"], "work_papercut");
    assert!(tools[2]["prompt_fragment"].is_object());
    assert!(!String::from_utf8_lossy(&output.stdout).contains("CONTEXT_DISCOVERY_CANARY"));
    assert!(!root.path().join("state").exists());
    assert!(!root.path().join("runtime").exists());
}

/// The collector ignores the runtime-only state-access force while it still
/// validates the environment it uses to choose and configure extensions.
#[test]
fn declaration_cli_ignores_runtime_state_access_environment() {
    let root = tempfile::tempdir().expect("tempdir");
    let run = |enable| {
        inspection_command(root.path())
            .env("TAU_EXTENSION_TAU_STATE_ACCESS", "not-a-mode")
            .env("TAU_ENABLE_EXTENSIONS", enable)
            .args([
                "--disable-extensions-all",
                "--enable-extension",
                "std-utils",
                "dev",
                "preview-declarations",
            ])
            .output()
            .expect("run declaration CLI")
    };
    let output = run("std-utils");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).expect("JSON inventory");
    assert_eq!(value["extensions"][0]["outcome"], "complete_declarations");
    assert!(!root.path().join("state").exists());

    let output = run(",");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("TAU_ENABLE_EXTENSIONS") && stderr.contains("empty"),
        "{stderr}"
    );
}

/// Config-owned provider candidates survive inaccessible runtime credentials
/// and invalid state-owned profiles; neither runtime source is consulted or
/// changed.
#[test]
fn declaration_cli_provider_omits_state_profiles_and_credentials() {
    let root = tempfile::tempdir().expect("tempdir");
    let config = root.path().join("config/tau/providers/provider-builtin");
    std::fs::create_dir_all(&config).expect("config profiles");
    std::fs::write(
        config.join("fixture.json"),
        r#"{"kind":"chat_completions","base_url":"https://provider.example.invalid/v1","models":[{"id":"candidate"}],"credential":{"kind":"api_key","identity":"0123456789abcdef0123456789abcdef"}}"#,
    )
    .expect("config profile");
    let state = root
        .path()
        .join("state/tau/provider-state/provider-builtin");
    std::fs::create_dir_all(&state).expect("state canary root");
    let canary = state.join("fixture.json");
    std::fs::write(&canary, "STATE_PROFILE_MUST_NOT_BE_READ").expect("state canary");
    let output = inspect(root.path(), "provider-builtin");
    assert!(!output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).expect("JSON inventory");
    assert_eq!(value["extensions"][0]["outcome"], "partial");
    assert_eq!(value["extensions"][0]["state_settings_omitted"], true);
    assert_eq!(
        value["extensions"][0]["inventory"]["providers"][0]["models"][0]["id"],
        "fixture/candidate",
    );
    assert_eq!(
        std::fs::read_to_string(canary).expect("unchanged state"),
        "STATE_PROFILE_MUST_NOT_BE_READ"
    );
    assert_eq!(
        std::fs::read_dir(root.path().join("state/tau"))
            .expect("state")
            .count(),
        1
    );
    assert!(!root.path().join("runtime").exists());
}

/// A real unsupported component must not be started via its ordinary lifecycle.
#[test]
fn declaration_cli_reports_unsupported_without_fallback() {
    let root = tempfile::tempdir().expect("tempdir");
    let output = inspect(root.path(), "test-dummy");
    assert!(!output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).expect("JSON inventory");
    assert_eq!(value["extensions"][0]["outcome"], "unsupported");
    assert!(value["extensions"][0]["inventory"].is_null());
    assert!(!root.path().join("state").exists());
    assert!(!root.path().join("runtime").exists());
}

/// Both optional and required launch failures retain their configured origin.
#[test]
fn declaration_cli_reports_per_origin_resolution_failures() {
    for (require, timeout) in [(false, 10), (true, 10), (true, 0)] {
        let root = tempfile::tempdir().expect("tempdir");
        let config = root.path().join("config/tau");
        std::fs::create_dir_all(&config).expect("config");
        std::fs::write(
            config.join("harness.yaml"),
            format!("extensions:\n  broken:\n    command: []\n    require: {require}\n    startup_timeout_seconds: {timeout}\n"),
        )
        .expect("config");
        let output = inspect(root.path(), "broken");
        assert!(!output.status.success());
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).expect("report");
        assert_eq!(value["resolution_incomplete"], true);
        assert_eq!(value["extensions"].as_array().expect("origins").len(), 1);
        assert_eq!(value["extensions"][0]["instance"], "broken");
        assert_eq!(value["extensions"][0]["outcome"], "unavailable");
        assert!(value["extensions"][0]["inventory"].is_null());
        assert!(!root.path().join("state").exists());
    }
}

/// Unknown selections stop launches while preserving discoverable attribution;
/// malformed config cannot discover origins but still emits an incomplete
/// report.
#[test]
fn declaration_cli_global_resolution_errors_still_emit_json() {
    let root = tempfile::tempdir().expect("tempdir");
    let output = inspect(root.path(), "unknown-origin");
    assert!(!output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).expect("report");
    assert_eq!(value["resolution_incomplete"], true);
    let origins = value["extensions"].as_array().expect("origins");
    assert!(
        origins
            .iter()
            .any(|entry| entry["instance"] == "unknown-origin")
    );
    assert!(
        origins
            .iter()
            .all(|entry| entry["outcome"] == "unavailable")
    );
    let names: Vec<_> = origins
        .iter()
        .map(|entry| entry["instance"].as_str().expect("name"))
        .collect();
    assert!(names.windows(2).all(|pair| pair[0] < pair[1]));
    let config = root.path().join("config/tau");
    std::fs::create_dir_all(&config).expect("config");
    std::fs::write(
        config.join("harness.yaml"),
        "extensions: [INVALID_CONFIG_CANARY",
    )
    .expect("config");
    let output = inspect(root.path(), "std-utils");
    assert!(!output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).expect("report");
    assert_eq!(value["resolution_incomplete"], true);
    assert_eq!(value["extensions"], serde_json::json!([]));
    assert!(!String::from_utf8_lossy(&output.stdout).contains("INVALID_CONFIG_CANARY"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("INVALID_CONFIG_CANARY"));
    assert!(!root.path().join("state").exists());
    assert!(!root.path().join("runtime").exists());
}
