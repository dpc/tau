mod support;

use std::path::PathBuf;
use std::process::{Command, Stdio};

use support::isolated_tau_command;

/// Runs the exact public Tau binary with isolated state roots.
fn tau_command(temp: &tempfile::TempDir) -> Command {
    isolated_tau_command(
        std::env::var("CARGO_BIN_EXE_tau").expect("tau binary"),
        temp.path(),
    )
}

/// Unsupported launch options must fail before config selection, IPC or output.
#[test]
fn explicit_launch_flags_require_a_consumer() {
    let temp = tempfile::tempdir().expect("tempdir");
    let dump = temp.path().join("dump");
    for args in [
        &["--version"][..],
        &["init"],
        &["session", "list"],
        &["provider", "list"],
        &["component", "ext-shell"],
        &["component", "harness", "--initial-ui-stdio"],
        &[
            "--harness-config-file",
            "missing.yaml",
            "component",
            "harness",
            "--initial-ui-stdio",
        ],
        &[
            "dev",
            "dump-initial-prompt",
            "--out",
            dump.to_str().expect("path"),
            "--message",
            "hi",
        ],
        &["blob", "download", "tau-blob:000000000000000000000000"],
    ] {
        for flag in [
            &["--enable-extension", "bogus"][..],
            &["--disable-extension", "bogus"],
            &["--enable-extensions-all"],
            &["--disable-extensions-all"],
            &["--profile", "bogus"],
        ] {
            if args[0] == "blob" && flag[0] == "--profile" {
                continue;
            }
            let mut command = tau_command(&temp);
            if args[0] == "provider" {
                command.env("TAU_HARNESS_CONFIG_FILE", "missing-ambient.yaml");
            }
            let output = command.args(flag).args(args).output().expect("run Tau");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                !output.status.success() && stderr.contains(flag[0]) && stderr.contains("cannot"),
                "{flag:?} {args:?}: {stderr}"
            );
        }
    }
    assert!(!dump.exists());
}

/// These values must reach the real command or its configuration loader.
#[test]
fn launch_flags_preserve_payloads_and_supported_options() {
    let temp = tempfile::tempdir().expect("tempdir");
    for (args, expected) in [
        (
            &["provider", "list", "--disable-extensions-all"][..],
            "tau provider list accepts",
        ),
        (
            &["dev", "send", "s1", "text", "--enable-extension", "bogus"],
            "no running daemon for session `s1`",
        ),
        (
            &["--enable-extension", "bogus", "component", "harness"],
            "unknown extension in CLI override",
        ),
        (
            &[
                "--profile",
                "bogus",
                "--harness-config=sharing=null",
                "blob",
                "download",
                "tau-blob:000000000000000000000000",
            ],
            "unknown configuration profile: `bogus`",
        ),
        (
            &[
                "--harness-config-file",
                "missing-provider.yaml",
                "provider",
                "list",
            ],
            "missing-provider.yaml",
        ),
    ] {
        let output = tau_command(&temp).args(args).output().expect("run Tau");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && stderr.contains(expected),
            "{args:?}: {stderr}"
        );
    }
}

/// Inheritance restores normal ambient startup even inside a forwarded shell.
#[test]
fn nested_inherit_uses_the_ambient_config_file() {
    let temp = tempfile::tempdir().expect("tempdir");
    let output = tau_command(&temp)
        .env("TAU_FORWARDED_CONFIG_DIR", "forwarded")
        .env("TAU_HARNESS_CONFIG_FILE", "missing-ambient.yaml")
        .args(["exec", "--nested=inherit", "--json", "task"])
        .output()
        .expect("run Tau");
    assert!(!output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).expect("exec report");
    assert!(
        report["error"]["message"]
            .as_str()
            .expect("error message")
            .contains("missing-ambient.yaml"),
        "{report}"
    );
}

/// Two simultaneous runs can both start a harness; neither keeps scratch
/// directories after timing out during extension startup.
#[test]
fn isolated_exec_owns_only_its_temporary_roots() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    let temp = tempfile::tempdir().expect("tempdir");
    let config = temp.path().join("task.yaml");
    let record = r#"set -eu
test -z "${TAU_EXPLICIT_AGENTS_DIRS_ONLY+x}"
printf '%s\n' "$TAU_HARNESS_STATE_DIR" "$TAU_HARNESS_CACHE_DIR" "$TAU_HARNESS_RUNTIME_DIR" > "$RECORD"
: > "$RECORD.ready"
exec sleep 30"#;
    let settings = serde_json::json!({
        "extensions": {"core-shell": {
            "prefix": ["/bin/sh", "-c", record, "record"],
            "startup_timeout_seconds": 20
        }}
    });
    std::fs::write(&config, settings.to_string()).expect("write extension config");
    let saved = temp.path().join("saved");
    std::fs::create_dir(&saved).expect("create durable root");
    let mut children = ["one", "two"].map(|name| {
        let mut command = tau_command(&temp);
        if name == "two" {
            command.arg("--harness-state-dir").arg(&saved);
        }
        command
            .env("PATH", std::env::var_os("PATH").expect("PATH"))
            .env("RECORD", temp.path().join(name))
            .arg("--harness-config-file")
            .arg(&config)
            .args([
                "exec",
                "--nested=isolated",
                "--timeout",
                "6s",
                "--json",
                "task",
            ])
            .stdout(Stdio::piped())
            .spawn()
            .expect("start Tau")
    });
    let deadline = Instant::now() + Duration::from_secs(6);
    let [one, two] = ["one", "two"].map(|name| {
        while !temp.path().join(format!("{name}.ready")).exists() {
            assert!(Instant::now() < deadline, "missing {name} startup");
            std::thread::sleep(Duration::from_millis(10));
        }
        let paths = std::fs::read_to_string(temp.path().join(name)).expect("recorded paths");
        let paths: Vec<_> = paths.lines().map(PathBuf::from).collect();
        assert_eq!(paths.len(), 3);
        let root = paths[2].parent().expect("runtime parent");
        assert!(root.is_absolute());
        assert_eq!(
            root.metadata().expect("live scratch").permissions().mode() & 0o777,
            0o700
        );
        assert!(paths[1].starts_with(root));
        if name == "two" {
            assert_eq!(paths[0], saved);
        } else {
            assert!(paths[0].starts_with(root));
        }
        root.to_owned()
    });
    assert_ne!(one, two);
    for child in &mut children {
        assert!(child.try_wait().expect("live Tau").is_none());
    }
    for child in children {
        let output = child.wait_with_output().expect("wait for timeout");
        let report: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("exec report");
        assert_eq!(report["error"]["kind"], "timeout", "{report}");
    }
    assert!(saved.is_dir());
    assert!(!one.exists() && !two.exists());
}

/// Omitted resume targets preserve resume mode through public normalization, so
/// an incompatible ephemeral request fails instead of minting a fresh session.
#[test]
fn public_cli_preserves_omitted_resume_mode_with_ephemeral() {
    let temp = tempfile::tempdir().expect("tempdir");
    let output = tau_command(&temp)
        .args(["--ephemeral", "resume"])
        .output()
        .expect("run public tau");
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("--ephemeral cannot be combined with `tau resume`")
    );
}

/// Ambient launch-only configuration must not prevent attaching to an existing
/// daemon, because attachment reuses the daemon's already accepted settings.
/// This inventory covers every public launch override environment currently
/// consumed by the Tau CLI, so a future attach validation must update this
/// deliberate boundary.
#[test]
fn public_attach_ignores_all_ambient_launch_override_environments() {
    const AMBIENT_LAUNCH_OVERRIDES: &[(&str, &str)] = &[
        ("TAU_PROFILE", ""),
        ("TAU_ENABLE_EXTENSIONS", ","),
        ("TAU_EXTENSION_TAU_STATE_ACCESS", "not-a-mode"),
        ("TAU_EXTENSION_TAU_STATE_ACCESS", "hidden"),
        ("TAU_PROVIDER_ALIASES", "{"),
        ("TAU_MODEL_ALIASES", "{"),
        ("TAU_HARNESS_CONFIG_FILE", "missing-harness.yaml"),
    ];

    for (variable, value) in AMBIENT_LAUNCH_OVERRIDES {
        let temp = tempfile::tempdir().expect("tempdir");
        let output = tau_command(&temp)
            .env(variable, value)
            .arg("attach")
            .output()
            .expect("run public tau");
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(
            !output.status.success(),
            "{variable}={value:?} must reach attach resolution"
        );
        assert!(
            stderr.contains("no running sessions are available to attach"),
            "{variable}={value:?} must not alter attach dispatch: {stderr}"
        );
        assert!(
            !stderr.contains("cannot apply"),
            "{variable}={value:?} must be ignored rather than rejected: {stderr}"
        );
    }
}

/// The maintenance command can select a named file without adding CLI flags.
/// An explicit file beats both ambient sources; neither attempt loads the
/// intentionally broken discovered harness tree.
#[test]
fn public_print_tools_uses_explicit_file_from_environment_or_cli() {
    let temp = tempfile::tempdir().expect("tempdir");
    let work = temp.path().join("work");
    let config = work.join("portable");
    std::fs::create_dir_all(&config).expect("create discovered config root");
    std::fs::write(config.join("harness.yaml"), "bad yaml: [").expect("write broken discovery");
    std::fs::write(work.join("standalone.yaml"), "{}").expect("write explicit source");

    for (ambient, cli) in [
        ("standalone.yaml", &[][..]),
        (
            "missing.yaml",
            &["--harness-config-file", "standalone.yaml"][..],
        ),
    ] {
        let output = tau_command(&temp)
            .env("TAU_HARNESS_CONFIG_DIR", "portable")
            .env("TAU_HARNESS_CONFIG_FILE", ambient)
            .env("TAU_PROFILE", "missing-profile")
            .arg("--disable-extensions-all")
            .args(["dev", "print-tools"])
            .args(cli)
            .output()
            .expect("run public tau");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

/// Explicit launch flags remain errors during attach even though the matching
/// ambient launch-only environments are ignored, preventing a caller from
/// believing an existing daemon was reconfigured.
#[test]
fn public_attach_rejects_explicit_launch_override_flags() {
    for (arguments, variable, value, expected) in [
        (
            &["--profile", "focused", "attach"][..],
            "TAU_PROFILE",
            "",
            "`tau attach` cannot apply --profile",
        ),
        (
            &["--enable-extension", "std-pim", "attach"][..],
            "TAU_ENABLE_EXTENSIONS",
            ",",
            "extension enable/disable overrides",
        ),
        (
            &["--provider-alias", "default=work", "attach"][..],
            "TAU_PROVIDER_ALIASES",
            "{",
            "--provider-alias can only be used",
        ),
        (
            &["--model-alias", "fast=provider/model", "attach"][..],
            "TAU_MODEL_ALIASES",
            "{",
            "--model-alias can only be used",
        ),
    ] {
        let temp = tempfile::tempdir().expect("tempdir");
        let output = tau_command(&temp)
            .env(variable, value)
            .args(arguments)
            .output()
            .expect("run public tau");
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(!output.status.success(), "{arguments:?} must fail");
        assert!(
            stderr.contains(expected),
            "{arguments:?} must retain its explicit rejection over poisoned {variable}: {stderr}"
        );
    }
}

/// Version and offline trace ignore ambient aliases but still report explicit
/// incompatible flags before doing work.
#[test]
fn public_offline_commands_distinguish_alias_flags_from_environment() {
    let temp = tempfile::tempdir().expect("tempdir");
    let invoke = || {
        let mut cmd = tau_command(&temp);
        cmd.env("TAU_PROVIDER_ALIASES", "{")
            .env("TAU_MODEL_ALIASES", "{");
        cmd
    };
    let output = invoke().arg("--version").output().expect("run public tau");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).starts_with("tau"));

    for args in [&["--version"][..], &["agent", "trace", "missing-agent"]] {
        for flag in [
            ["--provider-alias", "default=work"],
            ["--model-alias", "fast=provider/model"],
        ] {
            let output = invoke().args(flag).args(args).output().expect("run Tau");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "{args:?} {flag:?}");
            assert!(
                stderr.contains(flag[0]) && stderr.contains("cannot apply"),
                "{stderr}"
            );
        }
    }
}

/// Only tmux start launches Tau. Operations on an existing scratch session
/// should reach target lookup even with poisoned startup configuration.
#[test]
fn public_dev_tmux_checks_startup_environment_only_when_starting() {
    let temp = tempfile::tempdir().expect("tempdir");
    let cases = [
        (
            "TAU_PROFILE",
            "focused",
            "cannot use a configuration profile",
        ),
        ("TAU_PROVIDER_ALIASES", "{", "TAU_PROVIDER_ALIASES"),
        ("TAU_MODEL_ALIASES", "{", "TAU_MODEL_ALIASES"),
        ("TAU_ENABLE_EXTENSIONS", ",", "TAU_ENABLE_EXTENSIONS"),
        (
            "TAU_EXTENSION_TAU_STATE_ACCESS",
            "not-a-mode",
            "TAU_EXTENSION_TAU_STATE_ACCESS",
        ),
    ];
    for (key, value, diagnostic) in cases {
        let output = tau_command(&temp)
            .env(key, value)
            .args(["dev", "tmux", "start", "--scratch-root", "absent"])
            .output()
            .expect("run public tau");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{key}");
        assert!(stderr.contains(diagnostic), "{stderr}");
    }

    for action in ["capture", "send", "stop"] {
        let mut command = tau_command(&temp);
        command.envs(cases.map(|(key, value, _)| (key, value)));
        command.args(["dev", "tmux", action, "--scratch-root", "absent"]);
        if action == "send" {
            command.arg("hello");
        }
        let output = command.output().expect("run public tau");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{action}");
        assert!(
            stderr.contains("does not exist or is not a directory"),
            "{stderr}"
        );
    }
}

/// Both launch paths must still validate malformed public aliases: the outer
/// CLI before lowering them, and direct harness dispatch in its own loader.
#[test]
fn public_harness_startup_still_validates_ambient_aliases() {
    let temp = tempfile::tempdir().expect("tempdir");
    for args in [
        &["--prompt-stdin"][..],
        &["component", "harness"],
        &["component", "harness", "--initial-ui-stdio"],
    ] {
        for key in ["TAU_PROVIDER_ALIASES", "TAU_MODEL_ALIASES"] {
            let output = tau_command(&temp)
                .env(key, "{")
                .args(args)
                .stdin(Stdio::null())
                .output()
                .expect("run public tau");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "{args:?} {key}");
            assert!(stderr.contains(key) && stderr.contains("JSON"), "{stderr}");
        }
    }
}

/// The built-in debug dump keeps working in a shell with unrelated launch
/// configuration.
#[test]
fn public_dump_initial_prompt_ignores_ambient_launch_settings() {
    let temp = tempfile::tempdir().expect("tempdir");
    let dump = temp.path().join("dump");
    let invoke = || {
        let mut command = tau_command(&temp);
        command
            .args(["dev", "dump-initial-prompt", "--message", "hi", "--out"])
            .arg(&dump);
        command
    };
    let clean = invoke().output().expect("run public tau");
    let inherited = invoke()
        .env("TAU_PROFILE", "missing-profile")
        .env("TAU_PROVIDER_ALIASES", "{")
        .env("TAU_ENABLE_EXTENSIONS", ",")
        .env("TAU_EXTENSION_TAU_STATE_ACCESS", "not-a-mode")
        .output()
        .expect("run public tau");
    assert_eq!(
        String::from_utf8_lossy(&inherited.stderr),
        String::from_utf8_lossy(&clean.stderr),
    );
    assert_eq!(inherited.status, clean.status);
    assert_eq!(inherited.stdout, clean.stdout);
}
