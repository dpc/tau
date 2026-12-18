//! Start each host outside libtest, then embed from a worker thread.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::process::Command;

use tau_config::secret_sources::{SecretSourceError, SecretSources, take_secret_sources};
use tau_harness::{EmbeddedOptions, HarnessError, run_embedded_message_with_sources};

fn main() {
    if std::env::args().any(|arg| arg == "--ignored") {
        return;
    }
    if std::env::args().any(|arg| arg == "--list") {
        println!("embedded_environment: test");
        return;
    }
    if let Ok(case) = std::env::var("TAU_TEST_EMBEDDED_ENV") {
        let sources = if case == "snapshot" {
            // SAFETY: process entry, before starting the host thread.
            #[allow(unsafe_code)]
            unsafe {
                take_secret_sources().expect("take sources")
            }
        } else {
            SecretSources::default()
        };
        std::thread::spawn(move || embed(&case, sources))
            .join()
            .expect("join host thread");
        return;
    }
    for case in ["snapshot", "empty", "ambient", "ignored"] {
        let mut cmd = Command::new(std::env::current_exe().expect("test executable"));
        cmd.env_clear()
            .env("TAU_TEST_EMBEDDED_ENV", case)
            .env("TAU_BUILD", "host");
        if case == "snapshot" {
            cmd.env("TAU_SECRET_TOKEN", "test");
        } else if case != "empty" {
            cmd.env("TAU_SECRET_PRIVATE", OsStr::from_bytes(b"canary\xff"));
        }
        assert!(cmd.status().expect("run host").success(), "{case}");
    }
}

fn embed(case: &str, sources: SecretSources) {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    std::fs::write(
        root.join("harness.yaml"),
        r"
extensions:
  provider-builtin:
    enable: false
  core-shell:
    enable: false
  observer:
    command: [/missing-observer]
    require: true
    secrets:
      token: {}
",
    )
    .expect("write harness configuration");
    let options = EmbeddedOptions {
        dirs: Some(tau_config::settings::TauDirs {
            config_dir: Some(root.to_owned()),
            state_dir: Some(root.join("state")),
        }),
        ignore_startup_environment: case == "ignored",
        ..Default::default()
    };
    let error =
        run_embedded_message_with_sources(root, "test", "hello", options, Vec::new(), sources)
            .expect_err("expected startup failure");
    match case {
        // Only a resolved token should let the launch reach spawn.
        "snapshot" => assert!(matches!(error, HarnessError::ExtensionSpawn(_)), "{error}"),
        "empty" | "ignored" => assert!(
            matches!(
                error,
                HarnessError::SecretSource(SecretSourceError::MissingRequired { .. })
            ),
            "{error}"
        ),
        "ambient" => {
            let message = error.to_string();
            assert!(message.contains("take_secret_sources"), "{message}");
            assert!(!message.contains("canary") && !message.contains("PRIVATE"));
        }
        _ => unreachable!(),
    }
    if matches!(case, "ambient" | "ignored") {
        assert_eq!(
            std::env::var_os("TAU_SECRET_PRIVATE").as_deref(),
            Some(OsStr::from_bytes(b"canary\xff"))
        );
    }
    assert_eq!(std::env::var("TAU_BUILD").expect("inherited build"), "host");
    assert!(std::env::var_os("TAU_VERSION").is_none());
}
