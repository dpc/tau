//! Bounded child-daemon protocol support for deterministic acceptance.
#![allow(dead_code)]

use std::io::{Error as IoError, ErrorKind as IoErrorKind};
use std::os::fd::{AsFd as _, BorrowedFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::{fs as path_std_fs, thread};

use nix::sys::signal as path_nix_sys_signal;
use nix::{sys as path_nix_sys, unistd as path_nix_unistd};
use rustix_v1::process::{Pid as RustixPid, PidfdFlags, pidfd_open};
use tau_e2e_tests::DeterministicFixture;
use tau_proto::{
    ClientKind, Event, EventName, EventSelector, HarnessInputMessage, HarnessOutputMessage, Hello,
    Subscribe,
};
use tau_socket::{SocketPeer, SocketReceive};

use super::*;

/// Owns one daemon child and enforces bounded cleanup when a test returns
/// early through `?`.
pub(super) struct DaemonGuard {
    /// Killable test-only daemon process.
    child: Child,
    /// Whether a consuming shutdown method already reaped the daemon.
    completed: bool,
    /// Captured synthetic daemon diagnostic.
    stderr_path: std::path::PathBuf,
    /// Dedicated process group containing daemon and supervised extensions.
    pgid: nix::unistd::Pid,
    /// Stable readiness handle for parent-process termination.
    pidfd: OwnedFd,
    /// Unix socket that must disappear with this daemon generation.
    socket_path: std::path::PathBuf,
}

/// Proof handle for one forcibly terminated daemon generation.
pub(super) struct TerminatedDaemon {
    /// Former private process group.
    pgid: nix::unistd::Pid,
    /// Former generation-specific socket.
    socket_path: std::path::PathBuf,
}

impl TerminatedDaemon {
    /// Requires the old process group, socket, and durable session lock to be
    /// absent before another daemon generation starts.
    pub(super) fn require_gone(
        &self,
        harness_state_dir: &Path,
        session_id: &str,
    ) -> Result<(), String> {
        if process_group_exists(self.pgid) {
            return Err("crashed daemon process group still exists".to_owned());
        }
        if self.socket_path.exists() {
            return Err("crashed daemon socket still exists".to_owned());
        }
        let sessions = harness_state_dir.join("sessions");
        if tau_harness::session_is_locked(&sessions, session_id)
            .map_err(|error| format!("probe crashed daemon session lock: {error}"))?
        {
            return Err("crashed daemon session lock is still held".to_owned());
        }
        Ok(())
    }
}

impl DaemonGuard {
    /// Takes ownership of a freshly spawned private process group, including
    /// cleanup if opening its readiness descriptor fails.
    fn new(
        mut child: Child,
        stderr_path: PathBuf,
        socket: &Path,
        open: fn(u32) -> Result<OwnedFd, IoError>,
    ) -> Result<Self, IoError> {
        let pgid =
            path_nix_unistd::Pid::from_raw(child.id().try_into().expect("daemon pid fits i32"));
        let pidfd = open(child.id()).inspect_err(|_| cleanup_on_error(&mut child, pgid))?;
        Ok(Self {
            child,
            completed: false,
            stderr_path,
            pgid,
            pidfd,
            socket_path: socket.to_path_buf(),
        })
    }

    /// Returns the operating-system process identity used by fixture
    /// diagnostics.
    pub(super) fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Borrows the readiness descriptor that becomes readable at daemon exit.
    pub(super) fn pidfd(&self) -> BorrowedFd<'_> {
        self.pidfd.as_fd()
    }

    /// Reports a completed daemon parent without consuming cleanup ownership.
    pub(super) fn poll_exit_diagnostic(&mut self) -> Result<Option<String>, String> {
        let child = &mut self.child;
        let Some(status) = child.try_wait().map_err(|error| error.to_string())? else {
            return Ok(None);
        };
        let diagnostic =
            std::fs::read_to_string(&self.stderr_path).map_err(|error| error.to_string())?;
        Ok(Some(if diagnostic.is_empty() {
            format!("daemon status={status}; daemon_stderr=empty")
        } else {
            format!("daemon status={status}; daemon_stderr={diagnostic:?}")
        }))
    }

    /// Sends uncatchable termination to the complete private daemon process
    /// group and requires every member to disappear under a bounded deadline.
    ///
    /// Unlike [`Self::finish`], this deliberately does not require graceful
    /// socket cleanup or a successful parent exit.
    pub(super) fn kill_ungracefully(mut self) -> Result<TerminatedDaemon, String> {
        use std::os::unix::process::ExitStatusExt;

        path_nix_sys::signal::killpg(self.pgid, path_nix_sys_signal::Signal::SIGKILL)
            .map_err(|error| format!("kill deterministic daemon process group: {error}"))?;
        let deadline = Instant::now() + Duration::from_secs(5);
        let child = &mut self.child;
        let status = loop {
            match child.try_wait().map_err(|error| error.to_string())? {
                Some(status) => break status,
                None if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
                None => return Err("crashed daemon parent exceeded reap deadline".to_owned()),
            }
        };
        if status.signal() != Some(nix::libc::SIGKILL) {
            return Err(format!(
                "crashed daemon parent did not exit from SIGKILL: {status}"
            ));
        }
        self.completed = true;
        if !wait_for_process_group_exit(child, self.pgid) {
            return Err(group_timeout(self.pgid));
        }
        if self.socket_path.exists() {
            std::fs::remove_file(&self.socket_path)
                .map_err(|error| format!("remove dead daemon socket: {error}"))?;
        }
        let terminated = TerminatedDaemon {
            pgid: self.pgid,
            socket_path: self.socket_path.clone(),
        };
        Ok(terminated)
    }

    /// Waits within the cleanup deadline, reaps the daemon, and returns its
    /// terminal result.
    pub(super) fn finish(mut self) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(15);
        let child = &mut self.child;
        let status = loop {
            match child.try_wait().map_err(|error| error.to_string())? {
                Some(status) => break status,
                None if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
                // Drop owns bounded group termination and reaping on early
                // return.
                None => return Err("deterministic daemon exceeded shutdown deadline".to_owned()),
            }
        };
        self.completed = true;
        let clean_group_exit = wait_for_process_group_exit(child, self.pgid);
        if !clean_group_exit {
            force_process_group_cleanup(child, self.pgid)?;
        }
        if self.socket_path.exists() {
            return Err("daemon socket survived process-group cleanup".to_owned());
        }
        if !clean_group_exit {
            return Err(
                "daemon process group required forced cleanup after parent exit".to_owned(),
            );
        }
        if status.success() {
            Ok(())
        } else {
            let diagnostic =
                std::fs::read_to_string(&self.stderr_path).map_err(|error| error.to_string())?;
            Err(if diagnostic.is_empty() {
                format!("deterministic daemon exited with {status}")
            } else {
                diagnostic
            })
        }
    }
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        if !self.completed {
            cleanup_on_error(&mut self.child, self.pgid);
        }
    }
}

/// Spawns a daemon in its own process group.
pub(super) fn spawn_daemon(
    fixture: &DeterministicFixture,
    socket: &Path,
    status: tau_harness::SessionLaunchStatus,
) -> DaemonGuard {
    spawn_daemon_inner(fixture, socket, status, None)
}

/// Each CLI command gets isolated paths and no ambient credentials.
pub(super) fn cli(fixture: &DeterministicFixture) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_tau-e2e-cli"));
    command
        .env_clear()
        .envs(tau_test_support::llvm_profile_environment())
        .env("HOME", fixture.root().join("home"))
        .env("XDG_CONFIG_HOME", fixture.root().join("xdg-config"))
        .env("XDG_STATE_HOME", fixture.root().join("xdg-state"))
        .env("XDG_CACHE_HOME", fixture.root().join("xdg-cache"))
        .env("XDG_RUNTIME_DIR", fixture.runtime_dir())
        .env("LANG", "C.UTF-8");
    command
}

/// Runs the production foreground CLI path with the same bounded cleanup as
/// other subprocess tests.
pub(super) fn spawn_serve(
    fixture: &DeterministicFixture,
    socket: &Path,
    session: &str,
    mut command: Command,
) -> Result<DaemonGuard, IoError> {
    use std::io::{BufRead as _, BufReader, Read as _};
    use std::os::unix::net::UnixStream;

    fixture.mark_daemon_started();
    let stderr_path = fixture.root().join("serve.stderr");
    let (read, write) = UnixStream::pair()?;
    read.set_read_timeout(Some(Duration::from_secs(10)))?;
    let write: OwnedFd = write.into();
    let child = command
        .current_dir(fixture.root())
        .args([
            "serve",
            "--session",
            session,
            "--create-or-existing",
            "--ready-json",
        ])
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::from(write))
        .stderr(path_std_fs::File::create(&stderr_path)?)
        .spawn()?;
    let daemon = DaemonGuard::new(child, stderr_path, socket, open_pidfd)?;
    // The configured Command owns the remaining writer in the test process.
    drop(command);
    let mut record = String::new();
    BufReader::new(read.take(64 * 1024))
        .read_line(&mut record)
        .map_err(|error| IoError::other(format!("serve {session} readiness: {error}")))?;
    if !record.ends_with('\n') {
        let stderr = path_std_fs::read_to_string(&daemon.stderr_path)?;
        return Err(IoError::other(format!(
            "serve {session} did not emit a complete ready record: {stderr}"
        )));
    }
    let ready: serde_json::Value = serde_json::from_str(&record)?;
    assert_eq!(ready["session_id"].as_str(), Some(session));
    Ok(daemon)
}

/// Spawns a deterministic daemon with an exact session id and client budget.
pub(super) fn spawn_daemon_for_cli_unload(
    fixture: &DeterministicFixture,
    socket: &Path,
) -> DaemonGuard {
    spawn_daemon_inner_with_cli_override(
        fixture,
        socket,
        tau_harness::SessionLaunchStatus::New,
        "tau-zulip-bot",
        2,
    )
}

pub(super) fn spawn_daemon_inner_with_cli_override(
    fixture: &DeterministicFixture,
    socket: &Path,
    status: tau_harness::SessionLaunchStatus,
    session_id: &str,
    max_clients: usize,
) -> DaemonGuard {
    fixture.mark_daemon_started();
    let stderr_path = fixture.root().join("daemon-cli-unload.stderr");
    let stderr = path_std_fs::File::create(&stderr_path).expect("create daemon stderr");
    let child = Command::new(HARNESS_DAEMON)
        .env_clear()
        .envs(tau_test_support::llvm_profile_environment())
        .env("HOME", fixture.root().join("home"))
        .env("XDG_CONFIG_HOME", fixture.root().join("xdg-config"))
        .env("XDG_STATE_HOME", fixture.root().join("xdg-state"))
        .env("XDG_CACHE_HOME", fixture.root().join("xdg-cache"))
        .env("XDG_RUNTIME_DIR", fixture.runtime_dir())
        .env("LANG", "C.UTF-8")
        .env("TAU_E2E_SESSION_ID", session_id)
        .env("TAU_E2E_MAX_CLIENTS", max_clients.to_string())
        .env("TAU_E2E_RUNTIME_CLAIM", "1")
        .process_group(0)
        .arg(socket)
        .arg(fixture.harness_state_dir())
        .arg(fixture.root().join("config"))
        .arg(fixture.root().join("state"))
        .arg(status_label(status))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr))
        .spawn()
        .expect("spawn deterministic daemon");
    DaemonGuard::new(child, stderr_path, socket, open_pidfd)
        .expect("open deterministic daemon pidfd")
}

/// Closed durable cut supported by the deterministic output-length daemon.
#[derive(Clone, Copy, Debug)]
pub(super) enum OutputLengthCrashCut {
    /// Stop after the planned response and before scheduling its steer.
    PlannedResponse,
    /// Stop after the continuation steer and before scheduling its owner.
    ContinuationSteer,
    /// Stop after typed receipt plus its sender terminal are durable.
    TypedReceiptSenderTerminal,
    /// Stop after two provider responses in the resumed daemon.
    NextProviderResponse,
}

impl OutputLengthCrashCut {
    /// Returns the stable fixture-protocol identity and command-line value.
    pub(super) fn protocol_name(self) -> &'static str {
        match self {
            Self::PlannedResponse => "planned-response",
            Self::ContinuationSteer => "continuation-steer",
            Self::TypedReceiptSenderTerminal => "typed-receipt-sender-terminal",
            Self::NextProviderResponse => "next-provider-response",
        }
    }
}

/// Spawn one daemon generation with a one-shot post-commit crash barrier.
pub(super) fn spawn_daemon_at_output_length_cut(
    fixture: &DeterministicFixture,
    socket: &Path,
    status: tau_harness::SessionLaunchStatus,
    cut: OutputLengthCrashCut,
    reached_path: &Path,
) -> DaemonGuard {
    spawn_daemon_inner(
        fixture,
        socket,
        status,
        Some((cut, reached_path.to_path_buf())),
    )
}

fn spawn_daemon_inner(
    fixture: &DeterministicFixture,
    socket: &Path,
    status: tau_harness::SessionLaunchStatus,
    output_length_cut: Option<(OutputLengthCrashCut, PathBuf)>,
) -> DaemonGuard {
    // Mark orchestration incomplete until exact scenario consumption succeeds.
    fixture.mark_daemon_started();
    let stderr_path = fixture
        .root()
        .join(format!("daemon-{}.stderr", status_label(status)));
    let stderr = path_std_fs::File::create(&stderr_path).expect("create daemon stderr");
    let mut command = Command::new(HARNESS_DAEMON);
    command
        .env_clear()
        .envs(tau_test_support::llvm_profile_environment())
        .env("HOME", fixture.root().join("home"))
        .env("XDG_CONFIG_HOME", fixture.root().join("xdg-config"))
        .env("XDG_STATE_HOME", fixture.root().join("xdg-state"))
        .env("XDG_CACHE_HOME", fixture.root().join("xdg-cache"))
        .env("XDG_RUNTIME_DIR", fixture.runtime_dir())
        .env("LANG", "C.UTF-8")
        .process_group(0)
        .arg(socket)
        .arg(fixture.harness_state_dir())
        .arg(fixture.root().join("config"))
        .arg(fixture.root().join("state"))
        .arg(status_label(status));
    if fixture.core_shell_enabled() {
        command.arg(fixture.shell_base());
    }
    if fixture.dummy_enabled() {
        command.arg("--test-dummy");
    }
    if let Some((cut, reached_path)) = output_length_cut {
        command
            .arg("--output-length-cut")
            .arg(cut.protocol_name())
            .arg(reached_path);
    }
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr))
        .spawn()
        .expect("spawn deterministic daemon");
    DaemonGuard::new(child, stderr_path, socket, open_pidfd)
        .expect("open deterministic daemon pidfd")
}

fn process_group_exists(pgid: nix::unistd::Pid) -> bool {
    path_nix_sys::signal::killpg(pgid, None).is_ok()
}

fn wait_for_process_group_exit(child: &mut Child, pgid: nix::unistd::Pid) -> bool {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        // A zombie leader keeps the group visible. try_wait also returns
        // the cached status when finish or the crash path already reaped it.
        if matches!(child.try_wait(), Ok(Some(_))) && !process_group_exists(pgid) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn group_timeout(pgid: nix::unistd::Pid) -> String {
    format!(
        "daemon process group {pgid} still present after SIGKILL deadline; \
        unreaped zombies count as members. Check that PID 1 or a subreaper reaps orphans \
        (e.g. docker run --init)"
    )
}

fn cleanup_on_error(child: &mut Child, pgid: nix::unistd::Pid) {
    if let Err(error) = force_process_group_cleanup(child, pgid) {
        eprintln!("{error}");
    }
}

fn force_process_group_cleanup(child: &mut Child, pgid: nix::unistd::Pid) -> Result<(), String> {
    for signal in [
        path_nix_sys_signal::Signal::SIGTERM,
        path_nix_sys_signal::Signal::SIGKILL,
    ] {
        let _ = path_nix_sys::signal::killpg(pgid, signal);
        if wait_for_process_group_exit(child, pgid) {
            return Ok(());
        }
    }
    Err(group_timeout(pgid))
}

/// Exercises cleanup before the guard can return a readiness descriptor.
pub(super) fn assert_pidfd_failure_reaps_daemon() {
    let child = Command::new("sleep")
        .arg("30")
        .process_group(0)
        .spawn()
        .expect("spawn daemon stand-in");
    let pgid = path_nix_unistd::Pid::from_raw(child.id().try_into().expect("child pid fits i32"));
    let start = Instant::now();
    let result = DaemonGuard::new(child, PathBuf::new(), Path::new(""), |_| {
        Err(IoError::other("injected pidfd failure"))
    });
    assert!(result.is_err());
    assert!(!process_group_exists(pgid));
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "cleanup exhausted both grace periods"
    );
}

/// Requires successful `finish` to reject, rather than silently repair, a
/// leaked process-group member.
pub(super) fn assert_daemon_finish_rejects_a_lingering_process_group_member() {
    let tempdir = tempfile::TempDir::new().expect("tempdir");
    let stderr_path = tempdir.path().join("daemon.stderr");
    std::fs::write(&stderr_path, b"").expect("stderr file");
    let child = Command::new("sh")
        .arg("-c")
        .arg("sleep 30 & exit 0")
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn lingering process group");
    let pgid = path_nix_unistd::Pid::from_raw(child.id().try_into().expect("child pid fits i32"));
    let guard = DaemonGuard::new(
        child,
        stderr_path,
        &tempdir.path().join("absent.sock"),
        open_pidfd,
    )
    .expect("open lingering child pidfd");
    let error = guard.finish().expect_err("lingering member must fail");
    assert!(error.contains("required forced cleanup"), "{error}");
    assert!(!process_group_exists(pgid));
}

/// Opens one stable Linux child-exit readiness descriptor.
pub(super) fn open_pidfd(pid: u32) -> Result<OwnedFd, IoError> {
    let raw = i32::try_from(pid).map_err(|_| {
        IoError::new(
            IoErrorKind::InvalidInput,
            format!("child pid {pid} does not fit platform pid type"),
        )
    })?;
    let pid = RustixPid::from_raw(raw)
        .ok_or_else(|| IoError::new(IoErrorKind::InvalidInput, "child pid was not positive"))?;
    pidfd_open(pid, PidfdFlags::empty()).map_err(IoError::from)
}

pub(super) fn status_label(status: tau_harness::SessionLaunchStatus) -> &'static str {
    match status {
        tau_harness::SessionLaunchStatus::New => "new",
        tau_harness::SessionLaunchStatus::Resumed => "resumed",
    }
}

pub(super) fn connect_ui(socket: &Path) -> Result<SocketPeer, Box<dyn std::error::Error>> {
    connect_ui_with_selectors(socket, &[])
}

/// Attach with additional domain selectors in the initial subscription.
pub(super) fn connect_ui_with_selectors(
    socket: &Path,
    extra: &[EventName],
) -> Result<SocketPeer, Box<dyn std::error::Error>> {
    connect_session_ui(socket, extra, None)
}

/// Attach a passive UI to a daemon that requires an exact session claim.
pub(super) fn connect_session_ui(
    socket: &Path,
    extra: &[EventName],
    expected_session_id: Option<tau_proto::SessionId>,
) -> Result<SocketPeer, Box<dyn std::error::Error>> {
    connect_versioned_session_ui(
        socket,
        extra,
        expected_session_id,
        tau_proto::PROTOCOL_VERSION,
    )
}

pub(super) fn connect_versioned_session_ui(
    socket: &Path,
    extra: &[EventName],
    expected_session_id: Option<tau_proto::SessionId>,
    protocol_version: tau_proto::ProtocolVersion,
) -> Result<SocketPeer, Box<dyn std::error::Error>> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut peer = loop {
        match SocketPeer::connect(socket) {
            Ok(peer) => break peer,
            Err(error) if Instant::now() < deadline => {
                let _ = error;
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => return Err(error.into()),
        }
    };
    peer.send(&HarnessInputMessage::Hello(Hello {
        declaration_inspection: false,
        build_identity: None,
        protocol_version,
        client_name: tau_proto::ExtensionName::parse("tau-e2e-daemon")
            .expect("test extension name must satisfy the identifier grammar"),
        client_kind: ClientKind::Ui,
        expected_session_id,
        capabilities: Default::default(),
    }))?;
    let selectors = [
        EventName::AGENT_PROMPT_CREATED,
        EventName::SESSION_STARTED,
        EventName::SESSION_AGENT_LOADED,
        EventName::AGENT_STARTED,
        EventName::PROVIDER_PROMPT_SUBMITTED,
        EventName::PROVIDER_RESPONSE_FINISHED,
        EventName::AGENT_PROMPT_TERMINATED,
        EventName::AGENT_STATS_UPDATED,
        EventName::EXTENSION_EXITED,
        EventName::EXTENSION_RESTARTING,
        EventName::HARNESS_NOTICE,
        EventName::AGENT_METADATA_SET,
        EventName::EXTENSION_READY,
        EventName::EXTENSION_CONTEXT_READY,
        EventName::EXTENSION_SESSION_CONTEXT_READY,
        EventName::AGENT_REPLAY_COMPLETE,
        EventName::SESSION_REPLAY_COMPLETE,
        EventName::TOOL_RESULT,
        EventName::TOOL_RESULT_DISPLAY,
        EventName::TOOL_STARTED,
        EventName::TOOL_ERROR,
        EventName::TOOL_PROGRESS,
        EventName::TOOL_BACKGROUND_RESULT_DISPLAY,
        EventName::AGENT_STANDALONE_COMPACTION_STARTED,
        EventName::AGENT_STANDALONE_COMPACTION_FAILED,
        EventName::AGENT_COMPACTED,
    ]
    .into_iter()
    .chain(extra.iter().cloned())
    .map(EventSelector::Exact)
    .collect::<Vec<_>>();
    peer.send(&HarnessInputMessage::Subscribe(Subscribe {
        historical_selectors: selectors.clone(),
        live_selectors: selectors,
    }))?;
    Ok(peer)
}

/// Waits for successful exact-session live admission before sending work whose
/// transient correlation events would otherwise race a deferred cold replay.
pub(super) fn recv_until_session_replay_complete(
    peer: &mut SocketPeer,
) -> Result<(), Box<dyn std::error::Error>> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let observed = recv_observed_before(peer, deadline)?;
        match observed.event {
            Event::AgentReplayComplete(complete) if complete.error.is_some() => {
                return Err(format!("agent replay failed: {:?}", complete.error).into());
            }
            Event::SessionReplayComplete(complete) if !observed.replay => {
                if complete.session_id.as_str() != "deterministic-e2e-session" {
                    return Err("unexpected subscription session".into());
                }
                if let Some(error) = complete.error {
                    return Err(format!("session replay failed: {error}").into());
                }
                return Ok(());
            }
            _ => {}
        }
    }
}

pub(super) fn create_agent(
    peer: &mut SocketPeer,
    ctx_id: &str,
    prompt: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    peer.send(&HarnessInputMessage::emit(Event::UiCreateAgent(
        tau_proto::UiCreateAgent {
            response_schema: None,
            request_id: "deterministic-daemon-create".to_owned(),
            literal: false,
            session_id: "deterministic-e2e-session"
                .parse::<tau_proto::SessionId>()
                .expect("known-safe SessionId must be valid"),
            role: "deterministic-e2e".to_owned(),
            model_override: None,
            effort_override: None,
            metadata: Vec::new(),
            initial_prompt: Some(prompt.to_owned()),
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: Some(ctx_id.to_owned()),
            parent_agent: None,
            ephemeral: false,
        },
    )))?;
    Ok(())
}

/// Creates one durable agent in an explicitly named deterministic session.
pub(super) fn create_agent_in_session(
    peer: &mut SocketPeer,
    session_id: &str,
    ctx_id: &str,
    prompt: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    peer.send(&HarnessInputMessage::emit(Event::UiCreateAgent(
        tau_proto::UiCreateAgent {
            response_schema: None,
            request_id: "deterministic-daemon-create".to_owned(),
            literal: false,
            session_id: session_id.parse()?,
            role: "deterministic-e2e".to_owned(),
            model_override: None,
            effort_override: None,
            metadata: Vec::new(),
            initial_prompt: Some(prompt.to_owned()),
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: Some(ctx_id.to_owned()),
            parent_agent: None,
            ephemeral: false,
        },
    )))?;
    Ok(())
}

pub(super) fn submit_prompt(
    peer: &mut SocketPeer,
    agent_id: &tau_proto::AgentId,
    ctx_id: &str,
    prompt: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    submit_prompt_with_context(peer, agent_id, Some(ctx_id), prompt)
}

/// Sends a UI input without claiming a separately correlated response.
pub(super) fn submit_uncorrelated_prompt(
    peer: &mut SocketPeer,
    agent_id: &tau_proto::AgentId,
    prompt: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    submit_prompt_with_context(peer, agent_id, None, prompt)
}

fn submit_prompt_with_context(
    peer: &mut SocketPeer,
    agent_id: &tau_proto::AgentId,
    ctx_id: Option<&str>,
    prompt: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    peer.send(&HarnessInputMessage::emit(Event::UiPromptSubmitted(
        tau_proto::UiPromptSubmitted {
            response_schema: None,
            delivery_delay: None,
            literal: false,
            session_id: "deterministic-e2e-session"
                .parse::<tau_proto::SessionId>()
                .expect("known-safe SessionId must be valid"),
            text: prompt.to_owned(),
            agent_id: agent_id.clone(),
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: ctx_id.map(str::to_owned),
        },
    )))?;
    Ok(())
}

pub(super) fn cancel_prompt(
    peer: &mut SocketPeer,
    prompt: &tau_proto::AgentPromptCreated,
) -> Result<(), Box<dyn std::error::Error>> {
    peer.send(&HarnessInputMessage::emit(Event::UiCancelPrompt(
        tau_proto::UiCancelPrompt {
            session_id: "deterministic-e2e-session"
                .parse::<tau_proto::SessionId>()
                .expect("known-safe SessionId must be valid"),
            target_agent_id: Some(prompt.agent_id.clone()),
            agent_prompt_id: Some(prompt.agent_prompt_id.clone()),
        },
    )))?;
    Ok(())
}

pub(super) fn disconnect_ui(peer: &mut SocketPeer) -> Result<(), Box<dyn std::error::Error>> {
    peer.send(&HarnessInputMessage::Disconnect(tau_proto::Disconnect {
        reason: Some("test complete".to_owned()),
    }))?;
    Ok(())
}

pub(super) fn recv_event(peer: &mut SocketPeer) -> Result<Event, Box<dyn std::error::Error>> {
    Ok(recv_observed(peer)?.event)
}

/// Drains events already delivered before the daemon closes its socket.
pub(super) fn recv_remaining_events(
    peer: &mut SocketPeer,
) -> Result<Vec<Event>, Box<dyn std::error::Error>> {
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut events = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match peer.recv_timeout(remaining)? {
            SocketReceive::Message {
                message: HarnessOutputMessage::Deliver(delivery),
            } => events.push(delivery.into_parts().0),
            SocketReceive::Message {
                message: HarnessOutputMessage::Disconnect(_),
            }
            | SocketReceive::Closed => return Ok(events),
            SocketReceive::Message { .. } => {}
            SocketReceive::Timeout => {
                return Err("timed out draining terminal daemon events".into());
            }
        }
    }
}

pub(super) struct DaemonObserved {
    /// Delivered typed event.
    pub event: Event,
    /// Whether the delivery belongs to historical replay.
    pub replay: bool,
    /// Durable append timestamp when the event came from a journal.
    pub recorded_at: Option<tau_proto::UnixMicros>,
}

pub(super) fn recv_observed(
    peer: &mut SocketPeer,
) -> Result<DaemonObserved, Box<dyn std::error::Error>> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match peer.recv_timeout(remaining)? {
            SocketReceive::Message {
                message: HarnessOutputMessage::Deliver(delivery),
            } => {
                let (event, replay, recorded_at) = delivery.into_parts();
                return Ok(DaemonObserved {
                    event,
                    replay,
                    recorded_at,
                });
            }
            SocketReceive::Message {
                message: HarnessOutputMessage::Disconnect(disconnect),
            } => {
                return Err(disconnect
                    .reason
                    .unwrap_or_else(|| "daemon disconnected".to_owned())
                    .into());
            }
            SocketReceive::Message { .. } => {}
            SocketReceive::Timeout => return Err("timed out waiting for daemon event".into()),
            SocketReceive::Closed => return Err("daemon socket closed".into()),
        }
    }
}

/// Receives one delivered event before the caller's single causal deadline.
pub(super) fn recv_observed_before(
    peer: &mut SocketPeer,
    deadline: Instant,
) -> Result<DaemonObserved, Box<dyn std::error::Error>> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match peer.recv_timeout(remaining)? {
            SocketReceive::Message {
                message: HarnessOutputMessage::Deliver(delivery),
            } => {
                let (event, replay, recorded_at) = delivery.into_parts();
                return Ok(DaemonObserved {
                    event,
                    replay,
                    recorded_at,
                });
            }
            SocketReceive::Message {
                message: HarnessOutputMessage::Disconnect(disconnect),
            } => {
                return Err(disconnect
                    .reason
                    .unwrap_or_else(|| "daemon disconnected".to_owned())
                    .into());
            }
            SocketReceive::Message { .. } => {}
            SocketReceive::Timeout => return Err("causal daemon wait exceeded deadline".into()),
            SocketReceive::Closed => return Err("daemon socket closed".into()),
        }
    }
}

pub(super) fn recv_until_finished(
    peer: &mut SocketPeer,
) -> Result<tau_proto::ProviderResponseFinished, Box<dyn std::error::Error>> {
    loop {
        if let Event::ProviderResponseFinished(value) = recv_event(peer)? {
            return Ok(value);
        }
    }
}

pub(super) fn recv_until_finished_for(
    peer: &mut SocketPeer,
    prompt_id: &tau_proto::AgentPromptId,
) -> Result<tau_proto::ProviderResponseFinished, Box<dyn std::error::Error>> {
    loop {
        if let Event::ProviderResponseFinished(value) = recv_event(peer)?
            && &value.agent_prompt_id == prompt_id
        {
            return Ok(value);
        }
    }
}

pub(super) fn recv_until_created(
    peer: &mut SocketPeer,
    ctx_id: Option<&str>,
) -> Result<tau_proto::AgentPromptCreated, Box<dyn std::error::Error>> {
    loop {
        if let Event::AgentPromptCreated(value) = recv_event(peer)?
            && value.ctx_id.as_deref() == ctx_id
        {
            return Ok(value);
        }
    }
}

pub(super) fn recv_until_submitted(
    peer: &mut SocketPeer,
) -> Result<tau_proto::ProviderPromptSubmitted, Box<dyn std::error::Error>> {
    loop {
        if let Event::ProviderPromptSubmitted(value) = recv_event(peer)? {
            return Ok(value);
        }
    }
}
