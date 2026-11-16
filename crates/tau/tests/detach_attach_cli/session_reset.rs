//! Fixed-session service reset, readiness, and bootstrap through the real CLI.

use super::*;

const SESSION: &str = "reset-bot";

/// Child with private output captures and panic-safe cleanup.
struct ResetServer {
    /// Foreground daemon, retained until graceful shutdown or fallback reap.
    child: Child,
    /// Ready JSON must be the only stdout record.
    stdout: PathBuf,
    /// Startup diagnostics must never include bootstrap content.
    stderr: PathBuf,
}

impl ResetServer {
    /// Launches precisely the service entrypoint used by persistent bots.
    fn start(environment: &TestEnvironment, source: &Path, index: usize) -> Self {
        let stdout = environment.temp.path().join(format!("reset-{index}.out"));
        let stderr = environment.temp.path().join(format!("reset-{index}.err"));
        let child = environment
            .command()
            .args([
                "--role",
                "coordinator",
                "serve",
                "--session",
                SESSION,
                "--create-or-existing",
                "--reset-incompatible-session",
                "--ready-json",
                "--bootstrap-id",
                "bot-v1",
                "--bootstrap-prompt-file",
            ])
            .arg(source)
            .stdin(Stdio::null())
            .stdout(File::create(&stdout).expect("stdout capture"))
            .stderr(File::create(&stderr).expect("stderr capture"))
            .spawn()
            .expect("start service");
        Self {
            child,
            stdout,
            stderr,
        }
    }

    /// Waits for both successful readiness and the single bootstrapped member.
    fn ready_agent(&mut self, environment: &TestEnvironment) -> String {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let bytes = std::fs::read(&self.stdout).expect("stdout");
            assert!(
                self.child.try_wait().expect("child status").is_none(),
                "startup failed: {}",
                std::fs::read_to_string(&self.stderr).expect("stderr")
            );
            if bytes.last() == Some(&b'\n') {
                assert_eq!(bytes.iter().filter(|byte| **byte == b'\n').count(), 1);
                let ready: serde_json::Value =
                    serde_json::from_slice(&bytes).expect("ready JSON only");
                assert_eq!(ready["session_id"], SESSION);
                let output = environment
                    .command()
                    .args(["agent", "list", SESSION])
                    .output()
                    .expect("agents");
                let rows = String::from_utf8(output.stdout).expect("rows");
                if output.status.success() && rows.lines().count() == 1 {
                    return rows.split('\t').next().expect("id").to_owned();
                }
            }
            assert!(Instant::now() < deadline, "service did not become ready");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Clean shutdown commits bootstrap admission before another generation
    /// starts.
    fn stop(&mut self, environment: &TestEnvironment) {
        let metadata = environment.wait_for_metadata();
        let socket = environment.socket_for_claim(&metadata);
        assert!(
            Command::new("kill")
                .args(["-TERM", &self.child.id().to_string()])
                .status()
                .expect("signal")
                .success()
        );
        assert!(self.child.wait().expect("wait").success());
        environment.wait_for_runtime_pair_gone(&metadata, &socket);
        let bytes = std::fs::read(&self.stdout).expect("final stdout");
        assert_eq!(
            bytes.iter().filter(|byte| **byte == b'\n').count(),
            1,
            "diagnostics must not contaminate readiness"
        );
    }
}

impl Drop for ResetServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Service opt-in replaces undecodable old state with a fresh agent/bootstrap,
/// then preserves that generation and bootstrap dedupe on same-major restart.
/// A live runtime owner and malformed provenance both refuse without readiness.
#[test]
fn serve_reset_incompatible_session_is_fresh_and_bootstrap_is_at_most_once() {
    let environment = TestEnvironment::new();
    std::fs::write(
        environment.config_home.join("tau/harness.yaml"),
        r#"
extensions:
  provider-builtin: { enable: false }
  core-shell: { enable: false }
agents:
  role_groups:
    coordination:
      roles:
        coordinator: { order: 0 }
"#,
    )
    .expect("bootstrap role");
    let source = environment.temp.path().join("bootstrap.prompt");
    let secret = "reset-bootstrap-private-content";
    std::fs::write(&source, secret).expect("prompt");
    let mut first = ResetServer::start(&environment, &source, 1);
    let first_agent = first.ready_agent(&environment);
    first.stop(&environment);
    let session = environment.state_home.join("tau/sessions").join(SESSION);
    let marker = session.join("journal-wire-protocol");
    std::fs::write(
        &marker,
        format!(
            "tau-journal-wire {}.0\n",
            tau_proto::PROTOCOL_VERSION.major - 1
        ),
    )
    .expect("older writer");
    for name in ["events.cbor", "restore-events.cbor"] {
        std::fs::write(session.join(name), b"undecodable old journal").expect("old body");
    }
    let old_agent = environment
        .state_home
        .join("tau/agents")
        .join(&first_agent)
        .join("events.cbor");
    let old_agent_bytes = std::fs::read(&old_agent).expect("old agent transcript");
    let mut reset = ResetServer::start(&environment, &source, 2);
    let fresh_agent = reset.ready_agent(&environment);
    assert_ne!(
        first_agent, fresh_agent,
        "reset must not restore old agents"
    );
    let contender = environment
        .command()
        .args([
            "serve",
            "--session",
            SESSION,
            "--create-or-existing",
            "--reset-incompatible-session",
            "--ready-json",
        ])
        .output()
        .expect("contender");
    assert!(!contender.status.success());
    assert!(
        contender.stdout.is_empty(),
        "busy startup cannot publish readiness"
    );
    reset.stop(&environment);
    let diagnostic = std::fs::read_to_string(&reset.stderr).expect("reset diagnostic");
    assert!(
        diagnostic.contains("reset session reset-bot"),
        "{diagnostic}"
    );
    assert!(!diagnostic.contains(secret));
    assert_eq!(
        std::fs::read(old_agent).expect("shared agent preserved"),
        old_agent_bytes
    );

    std::fs::remove_file(&source).expect("force bootstrap dedupe without source");
    let mut resumed = ResetServer::start(&environment, &source, 3);
    assert_eq!(resumed.ready_agent(&environment), fresh_agent);
    resumed.stop(&environment);
    assert!(
        !std::fs::read_to_string(&resumed.stderr)
            .expect("resume diagnostic")
            .contains("reset session")
    );

    std::fs::write(&marker, b"unknown provenance").expect("malformed marker");
    let rejected = environment
        .command()
        .args([
            "serve",
            "--session",
            SESSION,
            "--create-or-existing",
            "--reset-incompatible-session",
            "--ready-json",
        ])
        .output()
        .expect("malformed startup");
    assert!(!rejected.status.success());
    assert!(rejected.stdout.is_empty());
    assert_eq!(
        std::fs::read(marker).expect("malformed marker preserved"),
        b"unknown provenance"
    );
}
