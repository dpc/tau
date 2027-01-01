mod support;

use std::ffi as path_std_ffi;
#[cfg(unix)]
use std::fs::Permissions;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::Barrier;

use support::IsolatedTau;

/// A portable-on-Unix configured extension command and its external launch
/// marker.
#[cfg(unix)]
struct PreviewSpawnCanary {
    /// Absolute executable path used in the extension configuration.
    command: std::path::PathBuf,
    /// Marker written as the command's quoted positional argument.
    marker: std::path::PathBuf,
}

#[cfg(unix)]
impl PreviewSpawnCanary {
    /// Configures an enabled external extension whose first action writes a
    /// marker outside Tau's cleanup roots. Unix gating is explicit because its
    /// script uses an absolute `/bin/sh` shebang.
    fn configure(home: &IsolatedTau) -> Self {
        let config_dir = home.path().join(".config/tau");
        let marker = home.path().join("preview-extension-spawned");
        let command_path = home.path().join("preview-spawn-canary");
        std::fs::create_dir_all(&config_dir).expect("create canary config directory");
        std::fs::write(&command_path, "#!/bin/sh\nprintf spawned > \"$1\"\n")
            .expect("write preview spawn canary");
        std::fs::set_permissions(&command_path, Permissions::from_mode(0o700))
            .expect("make preview spawn canary executable");
        let command = serde_json::to_string(&[
            command_path.to_str().expect("UTF-8 canary command path"),
            marker.to_str().expect("UTF-8 canary marker path"),
        ])
        .expect("serialize canary command");
        std::fs::write(
            config_dir.join("harness.yaml"),
            format!("extensions:\n  spawn-canary:\n    command: {command}\n"),
        )
        .expect("write preview spawn canary config");
        Self {
            command: command_path,
            marker,
        }
    }

    /// Proves the exact configured command writes its marker before a rejection
    /// assertion relies on the marker as a launch canary.
    fn run_positive_control(&self) {
        let status = Command::new(&self.command)
            .arg(&self.marker)
            .status()
            .expect("run preview spawn canary");
        assert!(status.success(), "preview spawn canary failed");
        assert!(
            self.marker.is_file(),
            "preview spawn canary did not create its marker"
        );
        std::fs::remove_file(&self.marker).expect("remove positive-control marker");
    }

    /// Confirms preview rejection did not reach configured-extension launch.
    fn assert_not_launched(&self) {
        assert!(
            !self.marker.exists(),
            "rejected preview launched the configured extension"
        );
    }
}

fn preview(home: &IsolatedTau, environment: Option<&str>, args: &[&str]) -> Output {
    let mut command = home.command(env!("CARGO_BIN_EXE_tau"));
    command.args(args);
    if let Some(environment) = environment {
        command.env("TAU_ENABLE_EXTENSIONS", environment);
    }
    command.output().expect("run tau preview")
}

/// Preview startup uses the explicit runtime root and checks the shortest
/// possible socket before launching the child.
#[test]
fn preview_socket_uses_short_names_and_reports_overlong_runtime_root() {
    let home = IsolatedTau::with_home(tempfile::tempdir_in("/tmp").expect("preview home"));
    let run = |len| {
        home.command(env!("CARGO_BIN_EXE_tau"))
            .env("TAU_HARNESS_RUNTIME_DIR", home.path().join("r".repeat(len)))
            .args(["--role", "engineer", "dev", "print-prompt"])
            .output()
            .expect("run preview")
    };
    let short = run(45);
    assert!(
        short.status.success(),
        "{}",
        String::from_utf8_lossy(&short.stderr)
    );
    let long = run(100);
    assert!(!long.status.success());
    assert!(String::from_utf8_lossy(&long.stderr).contains("shorter TAU_HARNESS_RUNTIME_DIR"));
}

/// Ensures a render subprocess applies profile main priorities before startup
/// selection, rather than falling back to navigation ordering.
#[test]
fn print_prompt_applies_main_priority_profile_stack_in_spawned_harness() {
    let home = IsolatedTau::new();
    let config_dir = home.path().join(".config/tau");
    std::fs::create_dir_all(&config_dir).expect("config directory");
    std::fs::write(
        config_dir.join("harness.yaml"),
        r#"
profiles:
  first:
    agents:
      role_groups:
        preview:
          roles:
            first-role: { main_priority: 100 }
  second:
    agents:
      role_groups:
        preview:
          roles:
            second-role: { main_priority: 0 }
agents:
  enable: false
  role_groups:
    preview:
      enable: true
      roles:
        first-role:
          prompt_fragments:
            - name: preview.first
              priority: 10
              text: FIRST PROFILE PREVIEW
        second-role:
          prompt_fragments:
            - name: preview.second
              priority: 10
              text: SECOND PROFILE PREVIEW
"#,
    )
    .expect("write profile fixture");

    let output = preview(
        &home,
        None,
        &["--profile", "first,second", "dev", "print-prompt"],
    );
    assert!(output.status.success(), "{:?}", output.stderr);
    let prompt = String::from_utf8(output.stdout).expect("UTF-8 prompt");
    assert!(
        !prompt.contains("FIRST PROFILE PREVIEW"),
        "earlier profile still selected the startup role: {prompt}"
    );
    assert!(
        prompt.contains("SECOND PROFILE PREVIEW"),
        "later profile did not select its startup role: {prompt}"
    );
}

/// Ensures a whitespace-normalized default profile reaches a spawned harness as
/// one profile rather than becoming absent or a differently parsed selection.
#[test]
fn print_prompt_forwards_normalized_default_profile_to_spawned_harness() {
    let home = IsolatedTau::new();
    let config_dir = home.path().join(".config/tau");
    std::fs::create_dir_all(&config_dir).expect("config directory");
    std::fs::write(
        config_dir.join("harness.yaml"),
        r#"
default_profile: " focused "
profiles:
  focused:
    agents:
      prompt_fragments:
        - name: preview.default
          priority: 10
          text: DEFAULT PROFILE PREVIEW
"#,
    )
    .expect("write default profile fixture");

    let output = preview(&home, None, &["--role", "engineer", "dev", "print-prompt"]);
    assert!(output.status.success(), "{:?}", output.stderr);
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("DEFAULT PROFILE PREVIEW"),
        "{:?}",
        output.stdout
    );
}

/// The preview child can change cwd, but it must still load the selected
/// overlay tree from the original invocation directory.
#[test]
fn print_agents_md_forwards_relative_config_tree_to_spawned_harness() {
    let home = IsolatedTau::new();
    let work = home.path().join("work");
    let tree = work.join("selected");
    let overlays = tree.join("harness.d");
    std::fs::create_dir_all(&overlays).expect("create selected tree");
    std::fs::create_dir(work.join("other-cwd")).expect("create preview cwd");
    std::fs::write(tree.join("harness.yaml"), "{}").expect("write base config");
    std::fs::write(
        overlays.join("10-invalid-role.yaml"),
        "agents:\n  role_groups:\n    missing-overlay-group: { invalid_overlay_key: true }\n",
    )
    .expect("write invalid overlay");

    let invoke = || {
        let mut command = home.command(env!("CARGO_BIN_EXE_tau"));
        command.args([
            "--disable-extensions-all",
            "--role",
            "overlay-role",
            "dev",
            "print-agents-md",
            "--workdir",
            "other-cwd",
        ]);
        command
    };
    for (ambient, extra) in [
        ("selected", &[][..]),
        ("missing", &["--harness-config-dir", "selected"][..]),
    ] {
        let mut command = invoke();
        command.env("TAU_HARNESS_CONFIG_DIR", ambient).args(extra);
        if !extra.is_empty() {
            command.env("TAU_HARNESS_CONFIG_FILE", "ignore-this-missing-file.yaml");
        }
        let output = command.output().expect("run preview with invalid overlay");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && stderr.contains("invalid_overlay_key"),
            "{stderr}"
        );
    }
    std::fs::write(
        overlays.join("10-invalid-role.yaml"),
        "agents:\n  role_groups:\n    custom:\n      enable: true\n      roles:\n        overlay-role: {}\n",
    )
    .expect("write custom role overlay");
    let output = invoke()
        .env("TAU_HARNESS_CONFIG_DIR", "missing")
        .env("TAU_HARNESS_CONFIG_FILE", "ignore-this-missing-file.yaml")
        .args(["--harness-config-dir", "selected"])
        .output()
        .expect("run preview with valid overlay");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn assert_no_runtime_pairs(home: &IsolatedTau) {
    let harnesses = home.runtime_path().join("tau/harnesses");
    if !harnesses.exists() {
        return;
    }
    for directory in ["claims", "sockets"] {
        let path = harnesses.join(directory);
        assert!(
            !path.exists()
                || std::fs::read_dir(path)
                    .expect("harness runtime leaf")
                    .next()
                    .is_none(),
            "preview must not leave a runtime claim or socket"
        );
    }
}

fn assert_no_durable_preview_artifacts(home: &IsolatedTau) {
    assert_eq!(
        std::fs::read(home.path().join(".state/tau/agents/seed/events.cbor"))
            .expect("read agent sentinel"),
        b"durable sentinel"
    );
    assert_eq!(
        std::fs::read(home.path().join(".cache/tau/ext/seed/value")).expect("read cache sentinel"),
        b"cache sentinel"
    );
    let mut agent_entries = std::fs::read_dir(home.path().join(".state/tau/agents"))
        .expect("read agent root")
        .map(|entry| entry.expect("read agent entry").file_name())
        .collect::<Vec<_>>();
    agent_entries.sort();
    assert_eq!(
        agent_entries,
        [std::ffi::OsString::from("seed")],
        "preview must not create another durable agent tree"
    );
    let sessions = home.path().join(".state/tau/sessions");
    assert!(
        !sessions.exists()
            || std::fs::read_dir(sessions)
                .expect("read sessions directory")
                .next()
                .is_none(),
        "preview must not create a resumable session"
    );
    assert_no_runtime_pairs(home);
}

/// Confirms rejected preview input leaves no daemon-discovery or persistent
/// session and agent artifacts.
fn assert_rejected_preview_has_no_state(home: &IsolatedTau) {
    for directory in [".state/tau/agents", ".state/tau/sessions"] {
        let path = home.path().join(directory);
        assert!(
            !path.exists()
                || std::fs::read_dir(&path)
                    .expect("read rejected preview state directory")
                    .next()
                    .is_none(),
            "rejected preview must not create durable state in {directory}"
        );
    }
    assert_no_runtime_pairs(home);
}

#[cfg(unix)]
fn state_tree_contents(root: &Path) -> Vec<(std::path::PathBuf, Option<Vec<u8>>)> {
    fn visit(root: &Path, path: &Path, entries: &mut Vec<(std::path::PathBuf, Option<Vec<u8>>)>) {
        let mut children = std::fs::read_dir(path)
            .expect("read state tree")
            .map(|entry| entry.expect("read state entry").path())
            .collect::<Vec<_>>();
        children.sort();
        for child in children {
            let relative = child
                .strip_prefix(root)
                .expect("state entry remains below root")
                .to_path_buf();
            if child.is_dir() {
                entries.push((relative, None));
                visit(root, &child, entries);
            } else {
                entries.push((
                    relative,
                    Some(std::fs::read(&child).expect("read state file")),
                ));
            }
        }
    }

    let mut entries = Vec::new();
    visit(root, root, &mut entries);
    entries
}

#[cfg(unix)]
fn make_tree_read_only(path: &Path) {
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt as _;

    if path.is_dir() {
        for entry in std::fs::read_dir(path).expect("read tree for permission change") {
            make_tree_read_only(&entry.expect("read permission entry").path());
        }
        std::fs::set_permissions(path, Permissions::from_mode(0o555))
            .expect("make directory read-only");
    } else {
        std::fs::set_permissions(path, Permissions::from_mode(0o444)).expect("make file read-only");
    }
}

/// Proves one developer render command avoids agent-store writes and preserves
/// output when durable Tau state is recursively read-only.
#[cfg(unix)]
fn assert_preview_runs_unflagged_without_writable_agent_store(command: &str) {
    let home = IsolatedTau::new();
    let state = home.path().join(".state");
    for directory in [
        ".config",
        ".cache",
        ".data",
        ".runtime",
        "work",
        ".state/tau/providers",
        ".state/tau/ext/core-shell",
        ".state/tau/secrets/ext/core-shell",
    ] {
        std::fs::create_dir_all(home.path().join(directory)).expect("create preview root");
    }

    let baseline = preview(&home, None, &["--role", "engineer", "dev", command]);
    assert!(
        baseline.status.success(),
        "{command}: {:?}",
        baseline.stderr
    );
    let agents = state.join("tau/agents");
    if agents.exists() {
        assert!(
            std::fs::read_dir(&agents)
                .expect("read baseline agent root")
                .next()
                .is_none(),
            "baseline preview persisted an agent"
        );
        std::fs::remove_dir(&agents).expect("remove empty baseline agent root");
    }
    let state_before = state_tree_contents(&state);
    make_tree_read_only(&state);

    let unflagged = preview(&home, None, &["--role", "engineer", "dev", command]);
    assert!(
        unflagged.status.success(),
        "{command} without --ephemeral: {:?}",
        unflagged.stderr
    );
    assert_eq!(
        unflagged.stdout, baseline.stdout,
        "{command} output changed"
    );

    let explicit = preview(
        &home,
        None,
        &["--ephemeral", "--role", "engineer", "dev", command],
    );
    assert!(
        explicit.status.success(),
        "{command} with --ephemeral: {:?}",
        explicit.stderr
    );
    assert_eq!(
        explicit.stdout, baseline.stdout,
        "{command} --ephemeral changed output"
    );
    assert_no_runtime_pairs(&home);
    assert_eq!(
        state_tree_contents(&state),
        state_before,
        "diagnostic commands changed durable state"
    );
}

/// `print-prompt` must remain output-identical without writable durable state.
#[cfg(unix)]
#[test]
fn print_prompt_runs_unflagged_without_writable_agent_store() {
    assert_preview_runs_unflagged_without_writable_agent_store("print-prompt");
}

/// `print-tools` must remain output-identical without writable durable state.
#[cfg(unix)]
#[test]
fn print_tools_runs_unflagged_without_writable_agent_store() {
    assert_preview_runs_unflagged_without_writable_agent_store("print-tools");
}

/// `print-skills` must remain output-identical without writable durable state.
#[cfg(unix)]
#[test]
fn print_skills_runs_unflagged_without_writable_agent_store() {
    assert_preview_runs_unflagged_without_writable_agent_store("print-skills");
}

/// `print-system-prompt` must remain output-identical without writable state.
#[cfg(unix)]
#[test]
fn print_system_prompt_runs_unflagged_without_writable_agent_store() {
    assert_preview_runs_unflagged_without_writable_agent_store("print-system-prompt");
}

/// Render previews do not create durable session/agent artifacts or leak
/// runtime discovery pairs while ordinary configured extensions initialize
/// their roots.
#[test]
fn previews_omit_durable_session_artifacts_across_success_failure_and_concurrency() {
    let home = IsolatedTau::new();
    std::fs::create_dir_all(home.path().join(".state/tau/agents/seed")).expect("seed state");
    std::fs::write(
        home.path().join(".state/tau/agents/seed/events.cbor"),
        b"durable sentinel",
    )
    .expect("write sentinel");
    std::fs::create_dir_all(home.path().join(".cache/tau/ext/seed")).expect("seed cache");
    std::fs::write(
        home.path().join(".cache/tau/ext/seed/value"),
        b"cache sentinel",
    )
    .expect("write cache sentinel");
    std::fs::create_dir_all(home.path().join(".config")).expect("config root");
    std::fs::create_dir_all(home.path().join(".data")).expect("data root");
    std::fs::create_dir_all(home.path().join("work")).expect("work root");
    for command in [
        "print-prompt",
        "print-skills",
        "print-tools",
        "print-system-prompt",
    ] {
        let output = preview(&home, None, &["--role", "engineer", "dev", command]);
        assert!(output.status.success(), "{:?}", output.stderr);
        assert_no_durable_preview_artifacts(&home);
    }

    let failure = preview(
        &home,
        None,
        &["--role", "missing-role", "dev", "print-tools"],
    );
    assert!(!failure.status.success());
    assert_no_durable_preview_artifacts(&home);

    let barrier = Barrier::new(3);
    std::thread::scope(|scope| {
        let mut threads = Vec::new();
        for command in ["print-prompt", "print-tools"] {
            let (home, barrier) = (&home, &barrier);
            threads.push(scope.spawn(move || {
                barrier.wait();
                preview(home, None, &["--role", "engineer", "dev", command])
            }));
        }
        barrier.wait();
        for thread in threads {
            let output = thread.join().expect("preview thread");
            assert!(output.status.success(), "{:?}", output.stderr);
        }
    });
    assert_no_durable_preview_artifacts(&home);
}

/// A required fixture extension may synchronously write User-scope data during
/// Configure without making an ephemeral tool preview resumable.
#[test]
fn print_tools_allows_configure_time_user_data_without_durable_session() {
    let home = IsolatedTau::new();
    let config_dir = home.path().join(".config/tau");
    std::fs::create_dir_all(home.path().join("work")).expect("work directory");
    std::fs::create_dir_all(&config_dir).expect("config directory");
    std::fs::write(
        config_dir.join("harness.yaml"),
        "extensions:\n  test-dummy:\n    config:\n      configure_user_data_probe: true\n",
    )
    .expect("write fixture extension configuration");

    let output = preview(
        &home,
        Some("test-dummy"),
        &["--role", "engineer", "dev", "print-tools"],
    );

    assert!(output.status.success(), "{:?}", output.stderr);
    assert_eq!(
        std::fs::read(
            home.path()
                .join(".state/tau/ext/test-dummy/configure-probe")
        )
        .expect("read Configure-time probe"),
        b"configured"
    );
    let sessions = home.path().join(".state/tau/sessions");
    assert!(
        !sessions.exists()
            || std::fs::read_dir(sessions)
                .expect("read sessions directory")
                .next()
                .is_none(),
        "ephemeral diagnostics must not create resumable sessions"
    );
    assert_no_runtime_pairs(&home);
}

/// Configure-time writes routed through the spawned harness reach the selected
/// cache, not the XDG cache or durable state.
#[test]
fn print_tools_routes_extension_data_to_selected_cache_root() {
    let home = IsolatedTau::new();
    let work = home.path().join("work");
    std::fs::create_dir_all(&work).expect("create workdir");
    std::fs::write(
        work.join("standalone.yaml"),
        "extensions:\n  test-dummy:\n    config:\n      configure_cache_data_probe: true\n",
    )
    .expect("write fixture config");

    for (ambient, cli, selected) in [
        ("ambient-cache", &[][..], "ambient-cache"),
        (
            "ignored-cache",
            &["--harness-cache-dir", "cli-cache"][..],
            "cli-cache",
        ),
    ] {
        let output = home
            .command(env!("CARGO_BIN_EXE_tau"))
            .env("TAU_HARNESS_CONFIG_FILE", "standalone.yaml")
            .env("TAU_HARNESS_CACHE_DIR", ambient)
            .args(cli)
            .args(["--enable-extension", "test-dummy", "dev", "print-tools"])
            .output()
            .expect("probe cache through preview harness");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let probe = work.join(selected).join("ext/test-dummy/configure-probe");
        assert_eq!(
            std::fs::read(probe).expect("read cache probe"),
            b"configured"
        );
    }
    assert!(!work.join("ignored-cache").exists());
    for root in [".cache/tau", ".state/tau"] {
        assert!(
            !home
                .path()
                .join(root)
                .join("ext/test-dummy/configure-probe")
                .exists()
        );
    }
}

/// The stock prompt puts its built-in, capability-gated guidance before
/// configured text.
#[test]
fn print_system_prompt_places_harness_guidance_before_configured_fragments() {
    let home = IsolatedTau::new();
    let config_dir = home.path().join(".config/tau");
    std::fs::create_dir_all(&config_dir).expect("config directory");
    std::fs::write(
        config_dir.join("harness.yaml"),
        r#"
agents:
  prompt_fragments:
    - name: preview.custom
      priority: 999
      text: |-
        # Configured prompt
    - name: preview.epilogue
      section: epilogue
      priority: 0
      text: Configured epilogue
  role_groups:
    engineer:
      roles:
        engineer:
          enable_tools: [timer, request_attention, workdir]
        engineer-junior:
          disable_tools: [status, request_attention, agent_start, web_fetch]
          disable_tool_tags: ["shell:workdir"]
"#,
    )
    .expect("write prompt fixture");

    let render = |role| {
        let output = preview(
            &home,
            Some("std-websearch"),
            &["--role", role, "dev", "print-system-prompt"],
        );
        assert!(output.status.success(), "{:?}", output.stderr);
        String::from_utf8(output.stdout).expect("UTF-8 system prompt")
    };
    let prompt = render("engineer");
    assert!(prompt.starts_with("# Tau harness\n"));
    let status_trailer = "`tau-status: <working|waiting|blocked|done> - <short description>`";
    let capability_sections = [
        status_trailer,
        "append `tau-request-attention:",
        "### `timer` instructions",
        "## Web tools",
        "## Available agent roles for `agent_start`",
        "### Shell workdirs",
    ];
    let sections = [
        "# Tau harness",
        "\n\n## Context envelopes\n\n",
        "\n\n## Tool calling\n\n",
        "\n\n`tau-status: <working|waiting|blocked|done> - <short description>`\n\n",
        "\n\n### `papercut` instructions\n\n",
        "\n\n### `timer` instructions\n\n",
        "\n\n## Web tools",
        "\n\n## Available agent roles for `agent_start`",
        "\n\n### Shell workdirs",
        "\n\n# Configured prompt",
        "\n\n## Skills",
        "\n\nConfigured epilogue",
    ];
    let mut remaining = prompt.as_str();
    for section in sections {
        (_, remaining) = remaining
            .split_once(section)
            .unwrap_or_else(|| panic!("missing or misplaced {section:?} in:\n{prompt}"));
    }
    assert!(!prompt.contains("# Agent identity"));
    assert!(!prompt.contains("### `status` instructions"));
    assert!(!prompt.contains("A running snippet can call `request_attention`."));
    assert!(!prompt.contains("Prefer trailers over tool calls."));
    let restricted = render("engineer-junior");
    for section in capability_sections {
        assert_eq!(prompt.matches(section).count(), 1);
        assert!(
            !restricted.contains(section),
            "{section:?} in:\n{restricted}"
        );
    }
    assert!(restricted.contains("# Configured prompt"));
}

/// Prompt previews omit a conditionally empty shell fragment regardless of how
/// the extension is enabled, while retaining CLI precedence and the
/// built-in identity omission.
#[test]
fn print_prompt_omits_conditionally_empty_extension_fragment() {
    let home = IsolatedTau::new();
    let config_dir = home.path().join(".config/tau");
    std::fs::create_dir_all(&config_dir).expect("create config directory");
    std::fs::write(
        config_dir.join("harness.yaml"),
        "extensions:\n  core-shell:\n    enable: false\nagents:\n  enable_tools: [workdir]\n",
    )
    .expect("write harness config");

    let baseline = preview(&home, None, &["--role", "engineer", "dev", "print-prompt"]);
    let from_environment = preview(
        &home,
        Some("core-shell"),
        &["--role", "engineer", "dev", "print-prompt"],
    );
    let cli_disabled = preview(
        &home,
        Some("core-shell"),
        &[
            "--disable-extension",
            "core-shell",
            "--role",
            "engineer",
            "dev",
            "print-prompt",
        ],
    );
    let empty_environment = preview(
        &home,
        Some(" \t"),
        &["--role", "engineer", "dev", "print-prompt"],
    );
    for output in [
        &baseline,
        &from_environment,
        &cli_disabled,
        &empty_environment,
    ] {
        assert!(output.status.success(), "{:?}", output.stderr);
        assert!(
            !String::from_utf8_lossy(&output.stdout).contains("dev-preview-agent"),
            "built-in preview must omit fake agent identity"
        );
    }
    assert_eq!(baseline.stdout, cli_disabled.stdout);
    assert_eq!(baseline.stdout, empty_environment.stdout);
    assert_ne!(baseline.stdout, from_environment.stdout);
    assert!(
        String::from_utf8_lossy(&from_environment.stdout).contains("### Shell workdirs"),
        "{:?}",
        from_environment.stdout
    );
}

/// Ensures prompt previews initialize an ephemeral agent through extension
/// context readiness before strict role templates read its shell workdir.
#[test]
fn print_prompt_supplies_workdir_context_to_strict_role_template() {
    let home = IsolatedTau::new();
    let config_dir = home.path().join(".config/tau");
    std::fs::create_dir_all(config_dir.join("prompts")).expect("create prompts directory");
    std::fs::write(
        config_dir.join("prompts/workdir.hbs"),
        "{{#each agent_context.workdir}}preview workdir: {{value.path}}{{/each}}\n",
    )
    .expect("write strict workdir template");
    std::fs::write(
        config_dir.join("harness.yaml"),
        "agents:\n  role_groups:\n    engineer:\n      roles:\n        engineer:\n          prompt_override: workdir\n          enable_tools: [workdir]\n",
    )
    .expect("write harness config");

    let output = preview(
        &home,
        Some("core-shell"),
        &["--role", "engineer", "dev", "print-prompt"],
    );

    assert!(output.status.success(), "{:?}", output.stderr);
    assert!(
        String::from_utf8_lossy(&output.stdout).contains(&format!(
            "preview workdir: {}",
            home.path().join("work").display()
        )),
        "{:?}",
        output.stdout
    );
}

/// Ensures role-less developer previews use normal startup-role selection while
/// `--role` continues to select an explicit prompt and tool policy.
#[test]
fn previews_use_main_unless_explicitly_overridden() {
    let home = IsolatedTau::new();
    let config_dir = home.path().join(".config/tau");
    std::fs::create_dir_all(&config_dir).expect("create config directory");
    std::fs::write(
        config_dir.join("harness.yaml"),
        r#"agents:
  enable: false
  role_groups:
    preview:
      enable: true
      roles:
        preview-default:
          main_priority: 10
          order: 100
          prompt_fragments:
            - name: preview.default
              priority: 10
              text: DEFAULT PREVIEW ROLE
          tools: [read]
        preview-explicit:
          order: 0
          prompt_fragments:
            - name: preview.explicit
              priority: 10
              text: EXPLICIT PREVIEW ROLE
          tools: [grep]
"#,
    )
    .expect("write harness config");

    let default_prompt = preview(&home, None, &["dev", "print-prompt"]);
    let explicit_prompt = preview(
        &home,
        None,
        &["--role", "preview-explicit", "dev", "print-prompt"],
    );
    let default_tools = preview(&home, None, &["dev", "print-tools"]);
    let explicit_tools = preview(
        &home,
        None,
        &["--role", "preview-explicit", "dev", "print-tools"],
    );

    for output in [
        &default_prompt,
        &explicit_prompt,
        &default_tools,
        &explicit_tools,
    ] {
        assert!(output.status.success(), "{:?}", output.stderr);
    }
    assert!(String::from_utf8_lossy(&default_prompt.stdout).contains("DEFAULT PREVIEW ROLE"));
    assert!(!String::from_utf8_lossy(&default_prompt.stdout).contains("EXPLICIT PREVIEW ROLE"));
    assert!(String::from_utf8_lossy(&explicit_prompt.stdout).contains("EXPLICIT PREVIEW ROLE"));
    assert!(!String::from_utf8_lossy(&explicit_prompt.stdout).contains("DEFAULT PREVIEW ROLE"));

    // Exercise environment transport through the spawned render harness, not
    // just the in-process role selector.
    for (args, expected) in [
        (vec!["dev", "print-prompt"], "EXPLICIT PREVIEW ROLE"),
        (
            vec!["--role", "preview-default", "dev", "print-prompt"],
            "DEFAULT PREVIEW ROLE",
        ),
    ] {
        let output = home
            .command(env!("CARGO_BIN_EXE_tau"))
            .env("TAU_STARTUP_ROLE", "preview-explicit")
            .args(args)
            .output()
            .expect("preview with environment startup selection");
        assert!(output.status.success(), "{:?}", output.stderr);
        assert!(String::from_utf8_lossy(&output.stdout).contains(expected));
    }

    let tool_names = |output: &Output| {
        serde_json::from_slice::<Vec<serde_json::Value>>(&output.stdout)
            .expect("tool preview JSON")
            .into_iter()
            .map(|tool| {
                tool["name"]
                    .as_str()
                    .expect("tool definition name")
                    .to_owned()
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(tool_names(&default_tools), ["read"]);
    assert_eq!(tool_names(&explicit_tools), ["grep"]);
}

/// Ensures skill previews use the initialized agent's role-filtered snapshot
/// and provide both the human and machine-readable projections.
#[test]
fn print_skills_lists_only_effective_role_skills_in_markdown_and_json() {
    let home = IsolatedTau::new();
    let config_dir = home.path().join(".config/tau");
    let skills_dir = home.path().join(".config/agents/skills");
    std::fs::create_dir_all(&config_dir).expect("create config directory");
    std::fs::create_dir_all(skills_dir.join("default-only")).expect("create default skill");
    std::fs::create_dir_all(skills_dir.join("explicit-only")).expect("create explicit skill");
    std::fs::create_dir_all(home.path().join("work")).expect("create work directory");
    std::fs::write(
        config_dir.join("harness.yaml"),
        r#"agents:
  enable: false
  role_groups:
    preview:
      enable: true
      roles:
        preview-default: {}
        preview-explicit: {}
"#,
    )
    .expect("write harness config");
    let default_path = skills_dir.join("default-only/SKILL.md");
    std::fs::write(
        &default_path,
        "---\nname: default-only\ndescription: Default role skill.\nonly-roles: [preview-default]\n---\n",
    )
    .expect("write default role skill");
    let explicit_path = skills_dir.join("explicit-only/SKILL.md");
    std::fs::write(
        &explicit_path,
        "---\nname: explicit-only\ndescription: Explicit role skill.\nonly-roles: [preview-explicit]\n---\n",
    )
    .expect("write explicit role skill");

    let markdown = preview(
        &home,
        None,
        &["dev", "print-skills", "--format", "markdown"],
    );
    assert!(markdown.status.success(), "{:?}", markdown.stderr);
    let markdown = String::from_utf8(markdown.stdout).expect("UTF-8 Markdown");
    assert!(markdown.starts_with("# Available skills\n"));
    assert!(markdown.contains("## `default-only`"));
    assert!(markdown.contains(&format!("**Path:** `{}`", default_path.display())));
    assert!(markdown.contains("Default role skill."));
    assert!(!markdown.contains("explicit-only"));

    let json = preview(
        &home,
        None,
        &[
            "--role",
            "preview-explicit",
            "dev",
            "print-skills",
            "--format",
            "json",
        ],
    );
    assert!(json.status.success(), "{:?}", json.stderr);
    let skills =
        serde_json::from_slice::<Vec<serde_json::Value>>(&json.stdout).expect("skill preview JSON");
    let explicit = skills
        .iter()
        .find(|skill| skill["name"] == "explicit-only")
        .expect("explicit role skill");
    assert_eq!(
        explicit,
        &serde_json::json!({
            "name": "explicit-only",
            "path": explicit_path,
            "description": "Explicit role skill."
        })
    );
    assert!(skills.iter().all(|skill| skill["name"] != "default-only"));
}

/// Both additional-root transports reach the spawned harness, independent of
/// the shell extension.
#[test]
fn extra_harness_user_roots_supply_skills_and_instructions_without_shell_discovery() {
    let home = IsolatedTau::new();
    let roots = [
        (home.path().join(".config/agents"), "home-guide"),
        (home.path().join("environment-first"), "env-guide-a"),
        (home.path().join("environment-second"), "env-guide-b"),
        (home.path().join("flag:first"), "flag-guide-a"),
        (home.path().join("work/-flag-second"), "flag-guide-b"),
    ];
    for (root, name) in &roots {
        let skill_dir = root.join("skills").join(name);
        std::fs::create_dir_all(&skill_dir).expect("skill directory");
        std::fs::write(root.join("AGENTS.md"), format!("{name} instruction\n"))
            .expect("instructions");
        std::fs::write(
            skill_dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {name} description\nadvertise: true\n---\n"),
        )
        .expect("skill");
    }
    let environment = std::env::join_paths([
        roots[1].0.as_path(),
        Path::new(""),
        Path::new("../environment-second"),
    ])
    .expect("join environment roots");
    let work = home.path().join("work");
    std::fs::create_dir_all(&work).expect("work directory");
    std::fs::write(work.join("AGENTS.md"), "empty root must not select cwd\n")
        .expect("workdir instructions");
    for (command, marker) in [
        ("print-agents-md", "instruction"),
        ("print-skills", "description"),
    ] {
        let output = home
            .command(env!("CARGO_BIN_EXE_tau"))
            .current_dir(&work)
            .env("TAU_AGENTS_DIRS", &environment)
            .arg("--disable-extensions-all")
            .arg("--agents-dir")
            .arg(&roots[3].0)
            .args(["--agents-dir=-flag-second", "dev", command])
            .output()
            .expect("run discovery preview");
        assert!(
            output.status.success(),
            "{command}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = String::from_utf8(output.stdout).expect("UTF-8");
        let offsets = roots.each_ref().map(|(_, name)| {
            text.find(&format!("{name} {marker}"))
                .unwrap_or_else(|| panic!("missing {name} in {text}"))
        });
        if command == "print-agents-md" {
            assert!(offsets.is_sorted(), "user instruction order: {text}");
            assert!(!text.contains("empty root must not select cwd"));
        }
    }
}

/// An unencodable root fails at startup instead of corrupting discovery.
#[cfg(unix)]
#[test]
fn extra_harness_user_roots_reject_non_utf8_paths_on_both_transports() {
    use std::os::unix::ffi::OsStrExt as _;

    let home = IsolatedTau::new();
    let root = home
        .path()
        .join(path_std_ffi::OsStr::from_bytes(b"agents-\xff"));
    std::fs::create_dir_all(&root).expect("non-UTF-8 root");
    std::fs::write(root.join("AGENTS.md"), "unencodable instruction\n").expect("root instructions");
    for use_flag in [false, true] {
        let mut command = home.command(env!("CARGO_BIN_EXE_tau"));
        if use_flag {
            command.arg("--agents-dir").arg(&root);
        } else {
            command.env("TAU_AGENTS_DIRS", &root);
        }
        let output = command
            .args(["dev", "print-agents-md"])
            .output()
            .expect("run discovery preview");
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("additional agents directory")
                && stderr.contains("must have a UTF-8 path"),
            "{stderr}"
        );
    }
}

/// Skill listing depends on completed context discovery, not on the prompt
/// template used only to trigger that lifecycle.
#[test]
fn print_skills_survives_prompt_materialization_failure_after_discovery() {
    let home = IsolatedTau::new();
    let config_dir = home.path().join(".config/tau");
    let skill_dir = home.path().join(".config/agents/skills/available");
    std::fs::create_dir_all(config_dir.join("prompts")).expect("create prompts directory");
    std::fs::create_dir_all(&skill_dir).expect("create skill directory");
    std::fs::create_dir_all(home.path().join("work")).expect("create work directory");
    std::fs::write(
        config_dir.join("prompts/broken.hbs"),
        "{{unknown_helper \"value\"}}\n",
    )
    .expect("write prompt template");
    std::fs::write(
        config_dir.join("harness.yaml"),
        "agents:\n  role_groups:\n    preview:\n      roles:\n        preview:\n          prompt_override: broken\n",
    )
    .expect("write harness config");
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: available\ndescription: Available after discovery.\nadvertise: true\n---\n",
    )
    .expect("write skill");

    let prompt = preview(&home, None, &["--role", "preview", "dev", "print-prompt"]);
    assert!(
        !prompt.status.success(),
        "fixture prompt unexpectedly rendered: {:?}",
        prompt.stdout
    );

    let skills = preview(
        &home,
        None,
        &[
            "--role",
            "preview",
            "dev",
            "print-skills",
            "--format",
            "json",
        ],
    );
    assert!(skills.status.success(), "{:?}", skills.stderr);
    let skills =
        serde_json::from_slice::<Vec<serde_json::Value>>(&skills.stdout).expect("skill JSON");
    assert!(
        skills.iter().any(|skill| skill["name"] == "available"),
        "{skills:?}"
    );
    std::fs::write(
        home.path().join("work/AGENTS.md"),
        "Preview instructions.\n",
    )
    .expect("AGENTS fixture");
    for command in ["print-skills", "print-agents-md"] {
        let output = preview(&home, None, &["--role", "preview", "dev", command]);
        assert!(output.status.success(), "{:?}", output.stderr);
        let output = String::from_utf8(output.stdout).expect("envelope");
        assert!(output.starts_with(if command == "print-skills" {
            "<skills>\n"
        } else {
            "<agents_md "
        }));
        let expected = if command == "print-skills" {
            "Available after discovery."
        } else {
            "Preview instructions."
        };
        assert!(output.contains(expected));
    }
}

/// Explicit preview workdir uses the same role-filtered project discovery as
/// launching from that directory; it does not leak the caller's project or
/// loaded skill bodies.
#[test]
fn discovery_previews_match_launching_in_selected_workdir() {
    let home = IsolatedTau::new();
    let source = home.path().join("work");
    let target = home.path().join("target");
    let config = home.path().join(".config/tau");
    std::fs::create_dir_all(&config).expect("config");
    std::fs::write(config.join("harness.yaml"),
        "agents:\n  enable: false\n  role_groups:\n    preview:\n      enable: true\n      roles:\n        default-preview: { order: -100 }\n        chosen-preview: {}\n"
    ).expect("roles");
    for (directory, sentinel) in [(&source, "caller-only"), (&target, "target-only")] {
        let skills = directory.join(".agents/skills/example");
        std::fs::create_dir_all(&skills).expect("project");
        std::fs::write(
            directory.join("AGENTS.md"),
            format!(
                "---\nonly-roles: [chosen-preview]\n---\n{sentinel} instructions </agents_md>\n",
            ),
        )
        .expect("instructions");
        std::fs::write(skills.join("SKILL.md"), format!(
            "---\nname: example\ndescription: {sentinel} advertisement\nadvertise: true\nonly-roles: [chosen-preview]\n---\nNever preload this skill body.\n",
        )).expect("skill");
    }
    let target_text = target.to_str().expect("target path");
    for command in ["print-skills", "print-agents-md"] {
        let args = ["--role", "chosen-preview", "dev", command];
        let with_workdir = preview(
            &home,
            None,
            &[args[0], args[1], args[2], args[3], "--workdir", target_text],
        );
        let direct = home
            .command(env!("CARGO_BIN_EXE_tau"))
            .current_dir(&target)
            .args(args)
            .output()
            .expect("direct preview");
        assert!(with_workdir.status.success(), "{:?}", with_workdir.stderr);
        assert!(direct.status.success(), "{:?}", direct.stderr);
        assert_eq!(with_workdir.stdout, direct.stdout, "same initial snapshot");
        let text = String::from_utf8(with_workdir.stdout).expect("UTF-8");
        assert!(text.starts_with(if command == "print-skills" {
            "<skills>\n"
        } else {
            "<agents_md "
        }));
        assert!(text.contains("target-only"));
        assert!(!text.contains("caller-only"));
        assert!(!text.contains("only-roles:"));
        assert!(!text.contains("Never preload this skill body."));
        if command == "print-agents-md" {
            assert!(text.contains("&lt;/agents_md&gt;"));
        }
        let default_role = preview(&home, None, &["dev", command, "--workdir", target_text]);
        assert!(default_role.status.success(), "{:?}", default_role.stderr);
        assert!(
            !String::from_utf8(default_role.stdout)
                .expect("UTF-8")
                .contains("target-only"),
            "ordinary configured role must retain role filtering"
        );
    }
}

/// Checks the effective Python catalog for both shell edit styles and native
/// Codex search without a provider call.
#[test]
fn print_prompt_renders_python_tool_contracts() {
    let home = IsolatedTau::new();
    let config = home.path().join(".config/tau");
    let state = home.path().join(".state/tau");
    let settings = state.join("provider-state/provider-builtin");
    let credentials =
        state.join("secrets/ext/provider-builtin/providers/0123456789abcdef0123456789abcdef");
    for dir in [&config, &settings, &credentials] {
        std::fs::create_dir_all(dir).expect("create fixture directory");
    }
    std::fs::write(
        settings.join("chatgpt.json"),
        r#"{"kind":"chatgpt","credential":{"kind":"oauth","identity":"0123456789abcdef0123456789abcdef"}}"#,
    )
    .expect("write ChatGPT settings");
    std::fs::write(
        credentials.join("oauth.json"),
        r#"{"version":0,"kind":"chatgpt_oauth","access_token":"a","refresh_token":"r","expires_at_ms":18446744073709551615,"account_id":"fixture"}"#,
    )
    .expect("write synthetic ChatGPT credential");

    for (style, edit_guidance) in [
        (
            "replace",
            [
                "Each oldText must match exactly once in the original file",
                "omit read flags",
            ],
        ),
        (
            "edit",
            [
                "Use 1-based half-open ranges in the original file",
                "Set context_line to the exact original start line, including indentation, without read decorations",
            ],
        ),
    ] {
        std::fs::write(
            config.join("harness.yaml"),
            format!(
                r#"codemode: true
tool_policy:
  default_shell_tool_style: {style}
  rules:
    builtin.chatgpt-shell:
      enable: false
agents:
  role_groups:
    preview:
      roles:
        catalog:
          model: chatgpt/gpt-5.6-luna
          tools: [exec, read, edit, write, blob_export, blob_import, web_search]
          prompt_fragments:
            - name: preview.full
              priority: 10
              text: |
                BEGIN FULL CATALOG
                {full}
                END FULL CATALOG
"#,
                full = "{{{capabilities.tools.exec_catalog}}}"
            ),
        )
        .expect("write catalog preview config");
        let output = preview(
            &home,
            None,
            &[
                "--disable-extension",
                "std-websearch",
                "--role",
                "catalog",
                "dev",
                "print-prompt",
            ],
        );
        assert!(
            output.status.success(),
            "{style} preview failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let prompt = String::from_utf8(output.stdout).expect("UTF-8 prompt");
        // The default display defers search; role templates can still
        // inspect its complete granted signature and argument guidance.
        let (before, tail) = prompt
            .split_once("BEGIN FULL CATALOG")
            .expect("full catalog");
        let (full, after) = tail.split_once("END FULL CATALOG").expect("end catalog");
        let display = format!("{before}{after}");
        let (_, catalog) = display
            .split_once("### Python functions inside `exec`")
            .expect("Python catalog heading");
        assert!(!catalog.lines().any(|line| line.starts_with("web_search(")));
        assert!(
            catalog
                .lines()
                .any(|line| line.starts_with("More families: ") && line.contains("web"))
        );
        for (name, guidance) in [
            (
                "read",
                if style == "replace" {
                    ["offset: int = 1, limit: int", "next_offset"]
                } else {
                    [
                        "Use either ranges or top-level start_line/end_line",
                        "all line bounds are 1-based and inclusive",
                    ]
                },
            ),
            ("write", ["path: str, content: str", "write verbatim"]),
            ("edit", edit_guidance),
            ("blob_export", ["path: str", "<tau-blob:KEY>"]),
            (
                "blob_import",
                ["key: str", "bare 24-digit lowercase hex key"],
            ),
            (
                "web_search",
                [
                    "at most 4096 UTF-8 bytes each",
                    "Domain-restricted searches accept only query",
                ],
            ),
        ] {
            let prefix = format!("{name}(*,");
            let line = if name == "web_search" { full } else { catalog }
                .lines()
                .find(|line| line.starts_with(&prefix))
                .unwrap_or_else(|| panic!("{style} catalog is missing {name}"));
            for clause in guidance {
                assert!(
                    line.contains(clause),
                    "{style} {name} is missing {clause:?}: {line}"
                );
            }
        }
    }
}

/// Proves previews report exact-route uncertainty instead of inferring a
/// provider-visible surface when configured Codex metadata is unavailable.
#[test]
fn print_tools_requires_usable_exact_route_metadata() {
    let home = IsolatedTau::new();
    let config_dir = home.path().join(".config/tau");
    let settings_dir = home
        .path()
        .join(".state/tau/provider-state/provider-builtin");
    std::fs::create_dir_all(&config_dir).expect("create config directory");
    std::fs::create_dir_all(&settings_dir).expect("create provider settings directory");
    std::fs::create_dir_all(home.path().join("work")).expect("create work directory");
    std::fs::write(
        settings_dir.join("chatgpt.json"),
        r#"{
  "kind": "chatgpt",
  "credential": {
    "kind": "oauth",
    "identity": "0123456789abcdef0123456789abcdef"
  }
}"#,
    )
    .expect("write ChatGPT provider settings");
    std::fs::write(
        settings_dir.join("local.json"),
        r#"{
  "kind": "chat_completions",
  "base_url": "http://127.0.0.1:1/v1",
  "models": [{"id": "ordinary", "context_window": 32768}],
  "credential": {
    "kind": "api_key",
    "identity": "fedcba9876543210fedcba9876543210"
  }
}"#,
    )
    .expect("write ordinary provider settings");
    std::fs::write(
        config_dir.join("harness.yaml"),
        r#"agents:
  role_groups:
    preview:
      roles:
        codex-default:
          model: chatgpt/gpt-5.6-luna
        codex-explicit:
          model: chatgpt/gpt-5.6-luna
          tools: [read, grep, ls]
        ordinary-default:
          model: local/ordinary
"#,
    )
    .expect("write harness config");

    let preview_tools = |role: &str| preview(&home, None, &["--role", role, "dev", "print-tools"]);
    for role in ["codex-default", "codex-explicit"] {
        let output = preview_tools(role);
        assert!(output.status.success(), "{:?}", output.stderr);
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("provider-native replacement could not be resolved"),
            "{:?}",
            output.stderr
        );
    }

    let names = |role: &str| {
        let output = preview_tools(role);
        assert!(output.status.success(), "{:?}", output.stderr);
        let tools = serde_json::from_slice::<Vec<serde_json::Value>>(&output.stdout)
            .expect("tool preview JSON");
        assert!(
            tools
                .iter()
                .all(|tool| tool.get("model_visible_name").is_none()),
            "preview must expose only provider-visible names: {tools:?}"
        );
        tools
            .into_iter()
            .map(|tool| {
                tool["name"]
                    .as_str()
                    .expect("tool definition name")
                    .to_owned()
            })
            .collect::<Vec<_>>()
    };
    for role in ["codex-default", "ordinary-default"] {
        let tools = names(role);
        assert!(tools.iter().any(|name| name == "bash"), "{role}: {tools:?}");
        for hidden in [
            "shell",
            "exec_command",
            "apply_patch",
            "edit",
            "replace",
            "read",
            "write",
            "grep",
            "ls",
            "find",
            "workdir",
            "blob_import",
            "blob_export",
        ] {
            assert!(
                !tools.iter().any(|name| name == hidden),
                "{role}: {tools:?}"
            );
        }
    }
    assert_eq!(names("codex-explicit"), ["grep", "ls", "read"]);
}

/// Returns whether one successful tool preview exposes the test-dummy tool.
fn preview_has_test_dummy(output: &Output) -> bool {
    String::from_utf8_lossy(&output.stdout).contains("\"name\": \"restart_test_dummy\"")
}

/// A spawned preview must validate discovered settings with the same CLI
/// repairs as its parent, including names introduced before environment
/// enables.
#[test]
fn print_tools_applies_launch_flags_before_child_validation() {
    let home = IsolatedTau::new();
    let config = home.path().join(".config/tau");
    std::fs::create_dir_all(&config).expect("config directory");
    let file = config.join("harness.yaml");
    std::fs::write(
        &file,
        "extensions: { broken: { enable: true, command: [] } }",
    )
    .expect("broken extension");
    let rejected = preview(&home, None, &["dev", "print-tools"]);
    let stderr = String::from_utf8_lossy(&rejected.stderr);
    assert!(
        !rejected.status.success() && stderr.contains("extensions.broken.command"),
        "{stderr}"
    );

    let check = |env, args: &[&str]| {
        let output = preview(&home, env, args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Vec<serde_json::Value>>(&output.stdout).expect("JSON tool list");
    };
    check(
        None,
        &["--disable-extension", "broken", "dev", "print-tools"],
    );
    std::fs::write(&file, "extension_outer_prefix: [env]").expect("external prefix");
    check(
        None,
        &[
            "--harness-config=extension_filesystem_isolation=external",
            "--disable-extensions-all",
            "dev",
            "print-tools",
        ],
    );
    std::fs::write(&file, "{}").expect("empty config");
    check(
        Some("ad-hoc"),
        &[
            r#"--harness-config=extensions.ad-hoc.command=["/bin/true"]"#,
            "--disable-extensions-all",
            "dev",
            "print-tools",
        ],
    );
}

/// The public extension environment must enable test-dummy idempotently when
/// the same extension name appears more than once.
#[test]
fn print_tools_extension_environment_is_idempotent() {
    let home = IsolatedTau::new();
    let env_only = preview(
        &home,
        Some("test-dummy"),
        &["--role", "engineer", "dev", "print-tools"],
    );
    let duplicated = preview(
        &home,
        Some("test-dummy,test-dummy"),
        &["--role", "engineer", "dev", "print-tools"],
    );
    for output in [&env_only, &duplicated] {
        assert!(output.status.success(), "{:?}", output.stderr);
    }
    assert!(preview_has_test_dummy(&env_only));
    assert_eq!(env_only.stdout, duplicated.stdout);
}

/// A later CLI disable must override test-dummy enabled by the public
/// extension environment.
#[test]
fn print_tools_cli_disable_overrides_extension_environment() {
    let home = IsolatedTau::new();
    let disabled = preview(
        &home,
        Some("test-dummy"),
        &[
            "--disable-extension",
            "test-dummy",
            "--role",
            "engineer",
            "dev",
            "print-tools",
        ],
    );

    assert!(disabled.status.success(), "{:?}", disabled.stderr);
    assert!(!preview_has_test_dummy(&disabled));
}

/// A later CLI enable must override an earlier CLI disable in argv order.
#[test]
fn print_tools_cli_reenable_follows_ordered_disable() {
    let home = IsolatedTau::new();
    let reenabled = preview(
        &home,
        Some("test-dummy"),
        &[
            "--disable-extension",
            "test-dummy",
            "--enable-extension",
            "test-dummy",
            "--role",
            "engineer",
            "dev",
            "print-tools",
        ],
    );

    assert!(reenabled.status.success(), "{:?}", reenabled.stderr);
    assert!(preview_has_test_dummy(&reenabled));
}

/// Rejects malformed and unknown public extension input before configured
/// extension launch, leaving no discovery or durable-state artifacts.
#[cfg(unix)]
#[test]
fn previews_reject_invalid_extension_environment_before_startup() {
    for (value, diagnostic) in [
        ("test-dummy,,core-shell", "item 2 is empty"),
        ("not-configured", "unknown extension"),
    ] {
        let home = IsolatedTau::new();
        let spawn_canary = PreviewSpawnCanary::configure(&home);
        spawn_canary.run_positive_control();
        let output = preview(
            &home,
            Some(value),
            &["--role", "engineer", "dev", "print-tools"],
        );
        assert!(!output.status.success());
        assert!(output.stdout.is_empty(), "rejected preview wrote stdout");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("TAU_ENABLE_EXTENSIONS") && stderr.contains(diagnostic),
            "expected {diagnostic:?} extension-environment rejection: {stderr}"
        );
        spawn_canary.assert_not_launched();
        assert_rejected_preview_has_no_state(&home);
    }
}

/// Rejects non-UTF-8 public extension input before configured extension launch,
/// leaving no discovery or durable-state artifacts.
#[cfg(unix)]
#[test]
fn previews_reject_non_utf8_extension_environment() {
    use std::os::unix::ffi::OsStringExt as _;

    let home = IsolatedTau::new();
    let spawn_canary = PreviewSpawnCanary::configure(&home);
    spawn_canary.run_positive_control();
    let output = home
        .command(env!("CARGO_BIN_EXE_tau"))
        .env(
            "TAU_ENABLE_EXTENSIONS",
            path_std_ffi::OsString::from_vec(vec![0xff]),
        )
        .args(["--role", "engineer", "dev", "print-tools"])
        .output()
        .expect("run tau preview");
    assert!(!output.status.success());
    assert!(output.stdout.is_empty(), "rejected preview wrote stdout");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("TAU_ENABLE_EXTENSIONS") && stderr.contains("valid UTF-8"),
        "expected UTF-8 extension-environment rejection: {stderr}"
    );
    spawn_canary.assert_not_launched();
    assert_rejected_preview_has_no_state(&home);
}
