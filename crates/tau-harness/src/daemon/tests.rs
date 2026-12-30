use std::io::{BufReader, BufWriter, Read, Write};
use std::os::unix as path_std_os_unix;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::Command as path_std_process_Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};
use std::{collections as path_std_collections, fs, io as path_std_io, thread};

use tau_config::settings::TauDirs;
use tau_proto::{
    ClientKind, Event, EventName, EventSelector, HarnessInputMessage, HarnessOutputMessage, Hello,
    PROTOCOL_VERSION, PeerInputReader, PeerOutputWriter, Subscribe,
};
use tempfile::TempDir;

use super::*;
use crate::harness::Harness;

pub(super) mod finalization;
#[cfg(target_os = "linux")]
mod listener_fd_exhaustion;

/// Actual signal receipt must log its identity and preserve component default
/// termination as well as foreground first-graceful/second-default behavior.
/// Each case runs in a private subprocess so no live harness receives a signal.
#[test]
fn termination_signal_receipt_logs_and_preserves_exit_behavior() {
    use std::os::unix::process::ExitStatusExt as _;

    for foreground in [false, true] {
        for signal in [SIGINT, SIGTERM] {
            let output =
                path_std_process_Command::new(std::env::current_exe().expect("test executable"))
                    .args([
                        "--ignored",
                        "--exact",
                        "--nocapture",
                        "daemon::tests::termination_signal_receipt_child",
                    ])
                    .env("TAU_SIGNAL_TEST_FOREGROUND", foreground.to_string())
                    .env("TAU_SIGNAL_TEST_NUMBER", signal.to_string())
                    .output()
                    .expect("run isolated signal child");
            let stderr = String::from_utf8_lossy(&output.stderr);
            let final_signal = if foreground {
                if signal == SIGINT { SIGTERM } else { SIGINT }
            } else {
                signal
            };
            assert_eq!(
                output.status.signal(),
                Some(final_signal),
                "foreground={foreground}, first={signal}: {stderr}",
            );
            let receipts: Vec<_> = stderr
                .lines()
                .filter(|line| line.contains("harness received termination signal"))
                .collect();
            assert_eq!(receipts.len(), if foreground { 2 } else { 1 }, "{stderr}");
            for (index, receipt) in receipts.iter().enumerate() {
                let expected_signal = if index == 0 { signal } else { final_signal };
                assert!(
                    receipt.contains(&format!("signal={expected_signal} ")),
                    "{stderr}"
                );
                assert!(
                    receipt.contains(
                        signal_hook::low_level::signal_name(expected_signal)
                            .expect("known termination signal")
                    ),
                    "{stderr}",
                );
                assert!(receipt.contains("pid="), "{stderr}");
                let expected_action = if foreground && index == 0 {
                    "shutdown"
                } else {
                    "default_termination"
                };
                assert!(
                    receipt.contains(&format!("action=\"{expected_action}\"")),
                    "{stderr}"
                );
            }
        }
    }
}

/// Isolates process-global handlers and real signal termination from the test
/// runner; a watchdog makes a broken relay fail instead of hanging the parent.
#[test]
#[ignore = "run only through the isolated parent regression"]
fn termination_signal_receipt_child() {
    let foreground =
        std::env::var("TAU_SIGNAL_TEST_FOREGROUND").expect("foreground mode") == "true";
    let signal: i32 = std::env::var("TAU_SIGNAL_TEST_NUMBER")
        .expect("signal number")
        .parse()
        .expect("numeric signal");
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(10));
        std::process::exit(88);
    });
    tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .init();
    let (tx, rx) = mpsc::channel();
    spawn_termination_signal_forwarder(
        prepare_termination_signals().expect("install signal relay"),
        foreground.then_some(tx),
    )
    .expect("start signal relay");
    signal_hook::low_level::raise(signal).expect("signal this isolated child");
    if foreground {
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(5))
                .expect("graceful shutdown request"),
            HarnessEvent::Command(HarnessCommand::Shutdown(ShutdownCause::ExternalSignal)),
        ));
        // Waiting for the command above ensures the first signal was consumed
        // before the second, rather than depending on scheduling or sleeps.
        signal_hook::low_level::raise(if signal == SIGINT { SIGTERM } else { SIGINT })
            .expect("force this isolated child's default termination");
    }
    loop {
        thread::park();
    }
}

/// Endpoint setup must return a still-held session claim, so listener lifetime
/// never opens a window for a second daemon to acquire the same session.
#[test]
fn claimed_listener_retains_session_ownership_until_caller_releases_it() {
    let root = tempfile::Builder::new()
        .prefix("c")
        .tempdir()
        .expect("runtime root");
    runtime_dir::with_runtime_dir(Some(root.path()), || {
        let session_id = tau_proto::SessionId::parse("claimed-listener").expect("session id");
        let (claim, listener) =
            claim_session_listener(root.path(), &session_id, &mut None).expect("claim and bind");
        assert!(claim.socket_path().exists());
        assert!(runtime_dir::claim_session(root.path(), &session_id).is_err());
        drop(listener);
        assert!(runtime_dir::claim_session(root.path(), &session_id).is_err());
        drop(claim);
        let (claim, listener) =
            claim_session_listener(root.path(), &session_id, &mut None).expect("claim again");
        drop(listener);
        drop(claim);
    });
}

/// Occupied paths force a longer prefix without removing unrelated entries.
#[test]
fn claimed_listener_skips_occupied_paths() {
    let root = tempfile::tempdir().expect("runtime root");
    runtime_dir::with_runtime_dir(Some(root.path()), || {
        runtime_dir::prepare_harnesses_dir().expect("runtime directories");
        let id = tau_proto::SessionId::parse("occupied-listener").expect("session id");
        let key = blake3::hash(id.as_str().as_bytes()).to_hex();
        let path = runtime_dir::socket_path(&runtime_dir::harness_path_for_session(&id));
        std::fs::write(&path, b"occupied").expect("write obstruction");
        let second = path.with_file_name(format!("{}.sock", &key[..5]));
        let _other = UnixListener::bind(&second).expect("bind other listener");
        let (mut claim, _listener) =
            claim_session_listener(root.path(), &id, &mut None).expect("bind longer socket");
        claim.publish(false).expect("publish claim");
        assert_eq!(
            claim.socket_path(),
            path.with_file_name(format!("{}.sock", &key[..6]))
        );
        assert_eq!(
            runtime_dir::admitted_session_socket(&id).expect("resolve owned socket"),
            claim.socket_path()
        );
        assert_eq!(std::fs::read(&path).expect("read obstruction"), b"occupied");
        UnixStream::connect(second).expect("other listener survives");
    });
}

/// Teardown must report the original bootstrap error and fail closed on a
/// successful or missing result paired with a bootstrap-failure shutdown.
#[test]
fn bootstrap_shutdown_preserves_failure_and_rejects_inconsistent_results() {
    let error = bootstrap_shutdown_error(Ok(Err(HarnessError::Participant(
        "original bootstrap failure".to_owned(),
    ))));
    assert!(
        matches!(error, HarnessError::Participant(message) if message == "original bootstrap failure")
    );

    let error = bootstrap_shutdown_error(Ok(Ok(
        tau_proto::AgentId::parse("bootstrap-agent").expect("valid agent id")
    )));
    assert!(
        matches!(error, HarnessError::Participant(message) if message == "bootstrap failure shutdown carried a successful result")
    );

    let error = bootstrap_shutdown_error(Err(mpsc::RecvError));
    assert!(
        matches!(error, HarnessError::Participant(message) if message == "bootstrap failure shutdown lost its result")
    );
}

/// Bootstrap ids accept only the bounded stable ASCII generation grammar.
#[test]
fn bootstrap_id_validation_is_strict_and_semantic() {
    for valid in ["a", "telegram-v1", "telegram_v1", &"a".repeat(128)] {
        assert!(valid.parse::<BootstrapId>().is_ok(), "{valid}");
    }
    for invalid in ["", "contains.dot", "contains space", "é", &"a".repeat(129)] {
        assert!(invalid.parse::<BootstrapId>().is_err(), "{invalid}");
    }
}

/// Bootstrap source loading preserves whitespace and rejects empty or non-UTF-8
/// input.
#[test]
fn bootstrap_source_is_exact_utf8_and_nonempty() {
    let temp = TempDir::new().expect("tempdir");
    let source = temp.path().join("prompt");
    fs::write(&source, b" \n").expect("write whitespace prompt");
    assert_eq!(read_bootstrap_prompt(&source).expect("read prompt"), " \n");
    fs::write(&source, []).expect("write empty prompt");
    assert!(read_bootstrap_prompt(&source).is_err());
    fs::write(&source, [0xff]).expect("write invalid prompt");
    assert!(read_bootstrap_prompt(&source).is_err());
}

/// Ensures the embedded-options seam applies its explicit runtime parent and
/// restores ambient and nested roots after normal return and early exit.
#[test]
fn embedded_runtime_directory_scope_restores_after_return_and_early_exit() {
    let ambient = crate::runtime_dir::root_runtime_dir();
    let outer = TempDir::new().expect("outer runtime root");
    let inner = TempDir::new().expect("inner runtime root");
    let options = EmbeddedOptions::builder()
        .runtime_dir(outer.path().to_path_buf())
        .build();

    with_embedded_runtime_dir(options.clone(), |_| {
        assert_eq!(
            crate::runtime_dir::root_runtime_dir(),
            outer.path().join("tau")
        );
        crate::runtime_dir::with_runtime_dir(Some(inner.path()), || {
            assert_eq!(
                crate::runtime_dir::root_runtime_dir(),
                inner.path().join("tau")
            );
        });
        assert_eq!(
            crate::runtime_dir::root_runtime_dir(),
            outer.path().join("tau")
        );
    });
    assert_eq!(crate::runtime_dir::root_runtime_dir(), ambient);

    let early_exit = with_embedded_runtime_dir(options, |_| {
        crate::runtime_dir::with_runtime_dir(Some(inner.path()), || {
            Err::<(), _>("leave nested runtime scope")
        })?;
        Ok::<(), &str>(())
    });
    assert_eq!(early_exit, Err("leave nested runtime scope"));
    assert_eq!(crate::runtime_dir::root_runtime_dir(), ambient);
}

/// Ensures the reusable embedded echo fixture does not discover caller-owned
/// skills through the in-process shell extension.
#[test]
fn embedded_echo_fixture_ignores_ambient_discovery() {
    let ambient_home = TempDir::new().expect("ambient home");
    let ambient_skill_dir = ambient_home
        .path()
        .join(".config/agents/skills/ambient-shell-skill");
    fs::create_dir_all(&ambient_skill_dir).expect("ambient skill directory");
    fs::write(
        ambient_skill_dir.join("SKILL.md"),
        "---\nname: ambient-shell-skill\ndescription: ambient fixture\n---\n",
    )
    .expect("ambient skill");

    let output = path_std_process_Command::new(std::env::current_exe().expect("test executable"))
        .args([
            "--ignored",
            "--exact",
            "daemon::tests::embedded_echo_fixture_ignores_ambient_discovery_child",
        ])
        .env("HOME", ambient_home.path())
        .env("XDG_CONFIG_HOME", ambient_home.path().join(".config"))
        .output()
        .expect("run isolated fixture child");
    assert!(
        output.status.success(),
        "fixture child failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Exercises the public echo fixture with an ambient skill that would otherwise
/// enable the configured role.
#[test]
#[ignore = "run only through the isolated parent regression"]
fn embedded_echo_fixture_ignores_ambient_discovery_child() {
    let temp = TempDir::new().expect("fixture root");
    let config_dir = temp.path().join("config");
    fs::create_dir_all(&config_dir).expect("fixture config directory");
    fs::write(
        config_dir.join("harness.yaml"),
        r#"
agents:
  enable: false
  role_groups:
    fixture:
      enable: true
      roles:
        ambient-role:
          required_skills: [ambient-shell-skill]
"#,
    )
    .expect("fixture harness configuration");

    let error = run_embedded_message_with_echo(temp.path(), "fixture-session", "hello")
        .expect_err("fixture must not discover the ambient skill");
    assert!(error.to_string().contains("role `ambient-role` disabled"));
}

/// Runtime harness startup captures one canonical directory identity so symlink
/// aliases and parent components cannot leak into live-session responses.
#[test]
fn project_root_identity_is_canonical_and_requires_a_directory() {
    let temp = TempDir::new().expect("tempdir");
    let project = temp.path().join("project");
    let alias = temp.path().join("alias");
    let file = temp.path().join("file");
    fs::create_dir(&project).expect("project directory");
    path_std_os_unix::fs::symlink(&project, &alias).expect("project symlink");
    fs::write(&file, b"not a directory").expect("test file");

    assert_eq!(
        canonical_project_root(&alias).expect("canonical project root"),
        project.canonicalize().expect("canonical project directory")
    );
    assert!(
        canonical_project_root(&file)
            .expect_err("file project root")
            .to_string()
            .contains("not a directory")
    );
}

/// Protects the component startup source boundary: direct entrypoints ignore
/// inherited private transport while only spawned initial-UI children consume
/// it.
#[test]
fn component_launch_selects_private_transport_only_for_spawned_child() {
    assert!(
        !ComponentLaunch::Direct(Vec::new()).uses_spawned_transport(),
        "bare/direct harness entrypoints use typed overrides"
    );
    assert!(ComponentLaunch::SpawnedInitialUiStdio.uses_spawned_transport());
    let malformed = Some("not-json".into());
    let direct = vec![tau_config::settings::ExtensionCliOverride::Disable(
        "std-pim".to_owned(),
    )];
    assert_eq!(
        ComponentLaunch::Direct(direct.clone())
            .extension_overrides(malformed.clone())
            .expect("direct launch ignores inherited private transport"),
        direct
    );
    assert!(
        ComponentLaunch::SpawnedInitialUiStdio
            .extension_overrides(malformed)
            .is_err(),
        "spawned child must fail closed on malformed private transport"
    );
}

/// Ensures the synchronous daemon-message helper subscribes only to the
/// concrete trace events it consumes, instead of receiving every future event
/// in broad protocol categories.
#[test]
fn daemon_message_trace_subscription_uses_no_prefix_selectors() {
    let selectors = daemon_message_event_selectors();

    let expected = [
        EventName::AGENT_PROMPT_CREATED,
        EventName::UI_CREATE_AGENT_RESULT,
        EventName::AGENT_PROMPT_FAILED,
        EventName::PROVIDER_RESPONSE_FINISHED,
        EventName::AGENT_EXEC_FINAL,
        EventName::TOOL_PROGRESS,
        EventName::SHELL_COMMAND_PROGRESS,
        EventName::HARNESS_NOTICE,
        EventName::EXTENSION_STARTING,
        EventName::EXTENSION_READY,
        EventName::EXTENSION_EXITED,
        EventName::EXTENSION_RESTARTING,
    ]
    .into_iter()
    .map(EventSelector::Exact)
    .collect::<Vec<_>>();

    assert_eq!(selectors, expected);
}

/// Daemon trace correlation binds the first created-agent prompt only, rejects
/// a foreign agent, and accepts later counters in the bound agent's prompt
/// chain.
#[test]
fn daemon_trace_correlation_requires_created_agent_and_binds_once() {
    let main = tau_proto::AgentId::parse("main").expect("agent id");
    let other = tau_proto::AgentId::parse("other").expect("agent id");
    let mut lifecycle = Vec::new();
    let mut progress = Vec::new();
    let mut prompt_index = None;
    let mut created_agent_id = Some(main.clone());
    let mut state = DaemonTraceState {
        ctx_id: "prompt-1",
        lifecycle_messages: &mut lifecycle,
        progress_messages: &mut progress,
        our_spid_counter: &mut prompt_index,
        created_agent_id: &mut created_agent_id,
    };
    let make_prompt =
        |agent_id: tau_proto::AgentId, prompt_id: &str| tau_proto::AgentPromptCreated {
            response_schema: None,
            reusable_system_prompt_bytes: None,
            agent_prompt_id: prompt_id.parse().expect("prompt id"),
            agent_id,
            session_id: tau_proto::SessionId::parse("session-1").expect("session id"),
            system_prompt: String::new(),
            context: tau_proto::PromptContext::default(),
            tools: Vec::new(),
            tools_ref: None,
            local_summary_continuation: Vec::new(),
            summary_time: None,
            hosted_tools: Vec::new(),
            model: "test/model".parse().expect("model id"),
            model_params: tau_proto::ModelParams::default(),
            tool_choice: Default::default(),
            originator: tau_proto::PromptOriginator::User,
            ctx_id: Some("prompt-1".to_owned()),
            compaction: None,
            operation: tau_proto::PromptOperation::Inference,
        };
    state.bind_prompt(&make_prompt(other.clone(), "ap-other-9"));
    assert_eq!(*state.our_spid_counter, None);
    state.bind_prompt(&make_prompt(main.clone(), "ap-main-2"));
    state.bind_prompt(&make_prompt(main.clone(), "ap-main-7"));
    assert_eq!(*state.our_spid_counter, Some(2));

    let make_finished =
        |agent_id: tau_proto::AgentId, prompt_id: &str| tau_proto::ProviderResponseFinished {
            dispatch_to_first_semantic_us: None,
            compaction_input_bytes: None,
            error_category: None,
            automatic_compaction_decision: None,
            agent_prompt_id: prompt_id.parse().expect("prompt id"),
            agent_id,
            output_items: Vec::new(),
            stop_reason: tau_proto::ProviderStopReason::EndTurn,
            error: None,
            failure_kind: None,
            context_limit_telemetry: None,
            interrupted_retry: false,
            accepted_trailer_text: Vec::new(),
            full_tool_call_displays: Vec::new(),
            streamed_tool_items: Vec::new(),
            final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
            recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
            output_length_disposition: tau_proto::OutputLengthDisposition::None,
            originator: tau_proto::PromptOriginator::User,
            usage: None,
            estimated_api_cost_rates: None,
            estimated_api_cost_increment: None,
            compaction_original_input_tokens: None,
            compaction_output_tokens: None,
            backend: None,
            provider_attempt: Default::default(),
            provider_response_id: None,
            ws_pool_delta: None,
        };
    assert!(!state.owns_finished(&make_finished(other, "ap-other-99")));
    assert!(state.owns_finished(&make_finished(main, "ap-main-3")));
}

/// Ensures dropping the listener forwarder wakes an idle poll/accept wait
/// without forwarding the internal wake endpoint as a harness client.
#[test]
fn listener_forwarder_drop_wakes_idle_accept() {
    let td = TempDir::new().expect("tempdir");
    let socket_path = td.path().join("daemon.sock");
    let listener = bind_listener(&socket_path).expect("bind listener");
    let (forwarder, rx) = spawn_waiting_test_forwarder(&listener);

    drop_forwarder_with_timeout(forwarder);

    assert!(
        rx.try_recv().is_err(),
        "wake endpoint must not be delivered as a daemon client"
    );
}

/// Ensures listener forwarder shutdown uses its owned wake endpoint rather than
/// relying on the daemon socket pathname to remain present.
#[test]
fn listener_forwarder_drop_wakes_after_socket_path_removed() {
    let td = TempDir::new().expect("tempdir");
    let socket_path = td.path().join("daemon.sock");
    let listener = bind_listener(&socket_path).expect("bind listener");
    let (forwarder, rx) = spawn_waiting_test_forwarder(&listener);

    fs::remove_file(&socket_path).expect("remove daemon socket path");
    drop_forwarder_with_timeout(forwarder);

    assert!(
        rx.try_recv().is_err(),
        "wake endpoint must not be delivered as a daemon client"
    );
}

/// Ensures listener forwarder shutdown is tied to the owned accept thread even
/// when another listener later occupies the same daemon socket pathname.
#[test]
fn listener_forwarder_drop_wakes_after_socket_path_replaced() {
    let td = TempDir::new().expect("tempdir");
    let socket_path = td.path().join("daemon.sock");
    let listener = bind_listener(&socket_path).expect("bind listener");
    let (forwarder, rx) = spawn_waiting_test_forwarder(&listener);

    fs::remove_file(&socket_path).expect("remove daemon socket path");
    let _replacement = bind_listener(&socket_path).expect("bind replacement listener");
    drop_forwarder_with_timeout(forwarder);

    assert!(
        rx.try_recv().is_err(),
        "wake endpoint must not be delivered as a daemon client"
    );
}

/// Ensures shutdown wakeup wins over a listener that is already receiving
/// clients, so lifecycle control cannot be starved by accept draining.
#[test]
fn listener_forwarder_drop_wakes_while_accept_ready() {
    let td = TempDir::new().expect("tempdir");
    let socket_path = td.path().join("daemon.sock");
    let listener = bind_listener(&socket_path).expect("bind listener");
    let (forwarder, rx) = spawn_waiting_test_forwarder(&listener);
    let (stop_tx, connector, _) = spawn_connection_producer(socket_path);
    let initial_traffic = rx.recv_timeout(Duration::from_secs(1));

    let drop_join = thread::spawn(move || {
        drop(forwarder);
    });
    let drop_result = join_thread_with_timeout(drop_join, Duration::from_secs(1));
    let _ = stop_tx.send(());
    drop(listener);
    let connector_result = join_thread_with_timeout(connector, Duration::from_secs(1));

    initial_traffic.expect("forwarder should accept at least one traffic client");
    drop_result.expect("forwarder drop should not wait for accept traffic to quiesce");
    connector_result.expect("connection producer should stop without waiting for accepts");
}

/// Shutdown wins when both descriptors are already readable at the same poll.
#[test]
fn listener_forwarder_poll_prefers_wake_over_queued_connection() {
    let td = TempDir::new().expect("tempdir");
    let socket_path = td.path().join("daemon.sock");
    let listener = UnixListener::bind(&socket_path).expect("bind listener");
    let _queued = UnixStream::connect(&socket_path).expect("queue connection without accepting");
    let (wake_rx, wake_tx) = UnixStream::pair().expect("wake pair");
    wake_tx.shutdown(Shutdown::Write).expect("signal wake");

    assert!(matches!(
        ListenerForwarder::poll_ready(&listener, &wake_rx).expect("poll readiness"),
        ListenerForwarderReady::Wake
    ));
}

/// Ensures the bounded traffic producer stops while an open listener leaves
/// repeated connection attempts unaccepted and its backlog under pressure.
#[test]
fn connection_producer_stops_with_live_unserviced_listener() {
    let td = TempDir::new().expect("tempdir");
    let socket_path = td.path().join("daemon.sock");
    let _listener = bind_listener(&socket_path).expect("bind listener");
    let (stop_tx, connector, attempts) = spawn_connection_producer(socket_path);

    wait_for_connection_attempts(&attempts, 192, Duration::from_secs(1));
    stop_tx.send(()).expect("stop connection producer");
    join_thread_with_timeout(connector, Duration::from_secs(1))
        .expect("connection producer should stop with the listener still open");
}

/// Ensures loss of the producer's stop sender requests shutdown rather than
/// leaving the worker to retry connections forever.
#[test]
fn connection_producer_stops_when_stop_sender_disconnects() {
    let td = TempDir::new().expect("tempdir");
    let socket_path = td.path().join("daemon.sock");
    let _listener = bind_listener(&socket_path).expect("bind listener");
    let (stop_tx, connector, _) = spawn_connection_producer(socket_path);

    drop(stop_tx);
    join_thread_with_timeout(connector, Duration::from_secs(1))
        .expect("disconnected stop channel should stop connection producer");
}

/// Ensures timeout cleanup detaches an unfinished worker instead of hiding the
/// recorded failure behind an unbounded join.
#[test]
fn thread_join_timeout_does_not_wait_for_blocked_worker() {
    let (release_tx, release_rx) = mpsc::channel();
    let blocked = thread::spawn(move || {
        // Let the elapsed assertion run even if the helper regresses to
        // joining.
        let _ = release_rx.recv_timeout(Duration::from_secs(2));
    });

    let started = Instant::now();
    let result = join_thread_with_timeout(blocked, Duration::from_millis(10));
    let _ = release_tx.send(());
    assert_eq!(result, Err("thread did not finish before timeout"));
    assert!(started.elapsed() < Duration::from_secs(1));
}

fn spawn_connection_producer(
    socket_path: PathBuf,
) -> (mpsc::Sender<()>, thread::JoinHandle<()>, Arc<AtomicUsize>) {
    let (stop_tx, stop_rx) = mpsc::channel();
    let attempts = Arc::new(AtomicUsize::new(0));
    let worker_attempts = Arc::clone(&attempts);
    let connector = thread::spawn(move || {
        loop {
            match stop_rx.try_recv() {
                Ok(()) | Err(mpsc::TryRecvError::Disconnected) => break,
                Err(mpsc::TryRecvError::Empty) => {}
            }
            let _ = tau_socket::SocketPeer::connect_with_timeouts(
                &socket_path,
                Duration::from_millis(1),
                Duration::from_millis(1),
            );
            worker_attempts.fetch_add(1, Ordering::Relaxed);
        }
    });
    (stop_tx, connector, attempts)
}

fn wait_for_connection_attempts(attempts: &AtomicUsize, minimum: usize, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while attempts.load(Ordering::Relaxed) < minimum {
        assert!(
            Instant::now() < deadline,
            "connection producer did not make {minimum} attempts before timeout"
        );
        thread::yield_now();
    }
}

fn join_thread_with_timeout(
    join: thread::JoinHandle<()>,
    timeout: Duration,
) -> Result<(), &'static str> {
    let deadline = Instant::now() + timeout;
    while !join.is_finished() {
        if Instant::now() >= deadline {
            return Err("thread did not finish before timeout");
        }
        thread::yield_now();
    }
    join.join().map_err(|_| "thread panicked")
}

fn spawn_waiting_test_forwarder(
    listener: &SocketListener,
) -> (ListenerForwarder, mpsc::Receiver<HarnessEvent>) {
    let (tx, rx) = mpsc::channel();
    let (before_wait_tx, before_wait_rx) = mpsc::channel();
    let forwarder = ListenerForwarder::spawn_for_test(
        listener.try_clone_raw_listener().expect("clone listener"),
        tx,
        before_wait_tx,
        ListenerForwarder::FD_RETRY_DELAY_MS,
    )
    .expect("spawn listener forwarder");
    before_wait_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("forwarder should reach poll wait");
    (forwarder, rx)
}

fn drop_forwarder_with_timeout(forwarder: ListenerForwarder) {
    let (done_tx, done_rx) = mpsc::channel();
    let join = thread::spawn(move || {
        drop(forwarder);
        let _ = done_tx.send(());
    });
    done_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("forwarder drop should wake and join accept thread");
    join.join().expect("drop thread should not panic");
}

/// Ensures startup failures are reported to the initial UI through the Tau
/// protocol, rather than requiring the UI to scrape harness stderr logs.
#[test]
fn startup_error_is_sent_as_protocol_disconnect() {
    let (harness_end, ui_end) = UnixStream::pair().expect("stream pair");
    let temp = TempDir::new().expect("temporary directory");
    let failing_parent = temp.path().join("regular-file-parent");
    std::fs::write(&failing_parent, b"not a directory").expect("create failing parent");
    let metadata_path = failing_parent.join("daemon.json");
    let error = tau_util_fs_err::write(&metadata_path, b"metadata")
        .expect_err("metadata write below a regular file must fail");

    send_initial_client_startup_error(
        Some(InitialClientStartupErrorOutput::Stream(harness_end)),
        &error,
    );

    let mut reader = PeerInputReader::new(BufReader::new(ui_end));
    let message = reader
        .read_message()
        .expect("read disconnect frame")
        .expect("disconnect frame");
    let HarnessOutputMessage::Disconnect(disconnect) = message else {
        panic!("expected disconnect frame");
    };
    let reason = disconnect.reason.expect("disconnect reason");
    assert!(reason.contains("harness startup failed"));
    assert!(reason.contains("failed to create file"));
    assert!(reason.contains(&metadata_path.display().to_string()));
}

/// Ensures daemon-owned startup failures after the initial UI has been accepted
/// are routed through the normal connection writer and flushed before the
/// process can exit, rather than falling back to EOF or racing a side-channel
/// write.
#[test]
fn post_accept_startup_error_is_sent_through_normal_writer() {
    fn echo_runner(r: UnixStream, w: UnixStream) -> Result<(), String> {
        crate::harness::run_echo_provider(r, w).map_err(|e| e.to_string())
    }

    let td = TempDir::new().expect("tempdir");
    let state_dir = td.path().join("state");
    let dirs = TauDirs {
        config_dir: Some(td.path().join("config")),
        state_dir: Some(td.path().join("runtime")),
    };
    let mut harness = Harness::new_with_provider(
        &state_dir,
        dirs,
        echo_runner,
        echo_tools(),
        "s1",
        tau_proto::SessionStartReason::Initial,
        crate::HarnessStorageMode::Durable,
    )
    .expect("harness");
    let (server_end, ui_end) = UnixStream::pair().expect("stream pair");
    let client_id = harness.accept_client(server_end).expect("accept client");
    let mut pre_accept_stream = None;

    let result = notify_startup_error_after_accept::<(), _>(
        Err(path_std_io::Error::other("marker write failed")),
        &mut pre_accept_stream,
        &mut harness,
        Some(&client_id),
    );

    assert!(result.is_err());
    drop(harness);
    let mut reader = PeerInputReader::new(BufReader::new(ui_end));
    let message = reader
        .read_message()
        .expect("read disconnect frame")
        .expect("disconnect frame");
    let HarnessOutputMessage::Disconnect(disconnect) = message else {
        panic!("expected disconnect frame");
    };
    let reason = disconnect.reason.expect("disconnect reason");
    assert!(reason.contains("harness startup failed"));
    assert!(reason.contains("marker write failed"));
    assert!(
        reader.read_message().expect("read terminal EOF").is_none(),
        "a complete queued Disconnect remains readable before socket EOF"
    );
}

thread_local! {
    pub(super) static FAIL_RELAY_SPAWN: std::cell::Cell<bool> = const {std::cell::Cell::new(false)};
}

/// The real daemon startup must publish its runtime claim before greeting the
/// authenticated initial UI, and a failure at that boundary must deliver the
/// exact terminal error without leaking an introduction.
#[test]
fn claim_publication_failure_precedes_initial_ui_introduction() {
    check_daemon_startup_failure(false);
}

#[test]
fn relay_failure_disconnects_initial_ui_before_claim_publication() {
    check_daemon_startup_failure(true);
}

fn check_daemon_startup_failure(fail_relay: bool) {
    let injected = if fail_relay {
        "injected relay failure"
    } else {
        "injected session claim publication failure"
    };

    let temp = tempfile::Builder::new()
        .prefix("t")
        .tempdir_in("/tmp")
        .expect("bounded tempdir");
    let runtime = temp.path().to_path_buf();
    let state = temp.path().join("state");
    let config = temp.path().join("config");
    fs::create_dir_all(&state).expect("state dir");
    fs::create_dir_all(&config).expect("config dir");
    let dirs = TauDirs {
        config_dir: Some(config),
        state_dir: Some(state),
    };
    let (server_end, ui_end) = UnixStream::pair().expect("initial UI pair");
    let startup_error_end = server_end.try_clone().expect("clone startup error stream");
    let publication_reached = Arc::new(AtomicBool::new(false));
    let hook_reached = Arc::clone(&publication_reached);
    let project_root = temp.path().to_path_buf();
    let runtime_for_daemon = runtime.clone();
    let (result_tx, result_rx) = mpsc::channel();
    let daemon = thread::spawn(move || {
        FAIL_RELAY_SPAWN.set(fail_relay);
        let result = runtime_dir::with_runtime_dir(Some(&runtime_for_daemon), || {
            run_harness_daemon_with_internal_tools_and_initial_client(
                &project_root,
                &Config::default(),
                "claim-publication-failure",
                ServeOptions {
                    exit_on_disconnect: true,
                    dirs: Some(dirs),
                    storage_mode: HarnessStorageMode::MemoryOnly,
                    ..Default::default()
                },
                HarnessSessionLaunchMode::New,
                Vec::new(),
                RuntimeHarnessLaunch {
                    environment: HarnessEnvironment(Ok(Default::default())),
                    extra_agents_dirs: Vec::new(),
                    ready_json: false,
                    prepare_configured_main: false,
                    initial_client: Some(InitialClient::Stream(server_end)),
                    initial_client_error_stream: Some(InitialClientStartupErrorOutput::Stream(
                        startup_error_end,
                    )),
                    introduction_notice_eligible: true,
                    termination_signals: fail_relay
                        .then(|| Signals::new(Vec::<i32>::new()).expect("empty signal source")),
                    bootstrap: None,
                    extension_stderr_mirror: None,
                    publish_session_claim: Some(Box::new(move |_, _| {
                        hook_reached.store(true, Ordering::SeqCst);
                        Err(path_std_io::Error::other(injected))
                    })),
                },
            )
        });
        let _ = result_tx.send(result);
    });

    let mut writer = PeerOutputWriter::new(BufWriter::new(
        ui_end.try_clone().expect("clone initial UI stream"),
    ));
    writer
        .write_message(&HarnessInputMessage::Hello(Hello {
            declaration_inspection: false,
            build_identity: None,
            protocol_version: PROTOCOL_VERSION,
            client_name: "claim-publication-test"
                .parse()
                .expect("valid initial UI name"),
            client_kind: ClientKind::Ui,
            expected_session_id: None,
            capabilities: Vec::new(),
        }))
        .expect("write initial UI hello");
    writer
        .write_message(&HarnessInputMessage::Subscribe(Subscribe {
            historical_selectors: vec![EventSelector::Exact(EventName::SESSION_REPLAY_COMPLETE)],
            live_selectors: Vec::new(),
        }))
        .expect("write initial UI subscribe");
    writer.flush().expect("flush initial UI handshake");

    ui_end
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("bound initial UI read");
    let mut reader = PeerInputReader::new(BufReader::new(ui_end));
    let mut introductions = 0;
    let disconnect = loop {
        let message = reader
            .read_message()
            .expect("read terminal startup result")
            .expect("startup must deliver a terminal Disconnect");
        match message {
            HarnessOutputMessage::Deliver(delivery) => {
                if matches!(
                    delivery.event(),
                    Event::HarnessNotice(notice)
                        if notice.kind == tau_proto::notice_kind::HARNESS_INTRODUCTION
                ) {
                    introductions += 1;
                }
            }
            HarnessOutputMessage::Disconnect(disconnect) => break disconnect,
            _ => {}
        }
    };

    assert_eq!(
        introductions, 0,
        "the initial UI must not be greeted before claim publication succeeds"
    );
    assert_eq!(
        disconnect.reason.as_deref(),
        Some(if fail_relay {
            "harness startup failed: I/O error: injected relay failure"
        } else {
            "harness startup failed: injected session claim publication failure"
        })
    );
    assert!(reader.read_message().expect("terminal EOF").is_none());
    assert_eq!(publication_reached.load(Ordering::SeqCst), !fail_relay);
    let result = result_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("daemon startup must terminate after publication failure");
    assert!(
        matches!(result, Err(HarnessError::Io(ref error)) if error.to_string() == injected),
        "daemon must preserve the injected publication error: {result:?}"
    );
    join_thread_with_timeout(daemon, Duration::from_secs(2))
        .expect("startup-failure daemon thread must finish");
    runtime_dir::with_runtime_dir(Some(&runtime), || {
        claim_session_listener(
            temp.path(),
            &tau_proto::SessionId::parse("claim-publication-failure").expect("session"),
            &mut None,
        )
        .expect("claim and bind immediately after failed startup");
    });
}

/// Ensures a fatal startup response cannot retain a writer, reader, cursor, and
/// transport forever when the accepted Unix-socket client does not read.
#[test]
fn post_accept_startup_error_cancels_a_blocked_socket_writer() {
    fn echo_runner(r: UnixStream, w: UnixStream) -> Result<(), String> {
        crate::harness::run_echo_provider(r, w).map_err(|e| e.to_string())
    }

    let td = TempDir::new().expect("tempdir");
    let state_dir = td.path().join("state");
    let dirs = TauDirs {
        config_dir: Some(td.path().join("config")),
        state_dir: Some(td.path().join("runtime")),
    };
    let mut harness = Harness::new_with_provider(
        &state_dir,
        dirs,
        echo_runner,
        echo_tools(),
        "s1",
        tau_proto::SessionStartReason::Initial,
        crate::HarnessStorageMode::Durable,
    )
    .expect("harness");
    let (mut server_end, mut ui_end) = UnixStream::pair().expect("stream pair");

    server_end
        .set_nonblocking(true)
        .expect("make fill writes nonblocking");
    let fill = [0_u8; 8 * 1024];
    loop {
        match server_end.write(&fill) {
            Ok(0) => panic!("socket fill made no progress"),
            Ok(_) => {}
            Err(error) if error.kind() == path_std_io::ErrorKind::WouldBlock => break,
            Err(error) => panic!("fill client receive queue: {error}"),
        }
    }
    loop {
        match server_end.write(&[0]) {
            Ok(1) => {}
            Ok(written) => panic!("single-byte socket fill wrote {written} bytes"),
            Err(error) if error.kind() == path_std_io::ErrorKind::WouldBlock => break,
            Err(error) => panic!("exhaust final client receive-queue capacity: {error}"),
        }
    }
    server_end
        .set_nonblocking(false)
        .expect("restore blocking writes");

    let event_log = Arc::clone(&harness.runtime_io.event_log);
    let baseline_consumers = event_log.consumer_count();
    let client_id = harness.accept_client(server_end).expect("accept client");
    assert_eq!(event_log.consumer_count(), baseline_consumers + 1);
    let mut pre_accept_stream = None;
    let watchdog_peer = ui_end.try_clone().expect("clone watchdog peer");
    let (cancel_tx, cancel_rx) = mpsc::channel();
    let watchdog = thread::spawn(move || {
        if cancel_rx.recv_timeout(Duration::from_secs(2)) == Err(mpsc::RecvTimeoutError::Timeout) {
            // Free a regressed synchronous writer so the timing assertion can
            // fail.
            watchdog_peer
                .shutdown(Shutdown::Both)
                .expect("cancel blocked socket");
        }
    });
    let started = Instant::now();
    let result = notify_startup_error_after_accept::<(), _>(
        Err(path_std_io::Error::other("blocked marker failure")),
        &mut pre_accept_stream,
        &mut harness,
        Some(&client_id),
    );
    let elapsed = started.elapsed();
    let _ = cancel_tx.send(());
    watchdog.join().expect("join socket watchdog");
    assert!(result.is_err());
    assert!(
        elapsed < Duration::from_secs(1),
        "fatal startup handling must not wait for the blocked socket writer"
    );
    assert!(harness.ui_runtime.client_writers.is_empty());

    let deadline = Instant::now() + Duration::from_secs(1);
    while event_log.consumer_count() != baseline_consumers && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        event_log.consumer_count(),
        baseline_consumers,
        "socket shutdown must wake the writer and retire its live cursor"
    );

    ui_end
        .set_read_timeout(Some(Duration::from_secs(1)))
        .expect("set bounded peer read");
    let mut scratch = [0_u8; 16 * 1024];
    loop {
        match ui_end.read(&mut scratch) {
            Ok(0) => break,
            Ok(_) => {}
            Err(error) if error.kind() == path_std_io::ErrorKind::ConnectionReset => break,
            Err(error) => panic!("shutdown transport must reach EOF or reset: {error}"),
        }
    }
}

/// A create rejection crosses only the initiating real socket and cannot leak
/// to a second attached socket without relying on in-memory bus inspection.
#[test]
fn create_agent_rejection_isolated_to_requester_socket() {
    fn echo_runner(r: UnixStream, w: UnixStream) -> Result<(), String> {
        crate::harness::run_echo_provider(r, w).map_err(|error| error.to_string())
    }

    fn recv_reply(peer: &mut SocketPeer) -> HarnessOutputMessage {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "timed out waiting for socket reply");
            match peer.recv_timeout(remaining).expect("decode socket reply") {
                SocketReceive::Message {
                    message: HarnessOutputMessage::UiQuitDispositionChanged(_),
                } => {}
                SocketReceive::Message {
                    message: HarnessOutputMessage::Deliver(ref delivery),
                } if matches!(delivery.event(), Event::SessionReplayComplete(replay) if replay.error.is_none()) =>
                    {}
                SocketReceive::Message { message } => return message,
                other => panic!("expected socket reply, got {other:?}"),
            }
        }
    }

    let td = TempDir::new().expect("tempdir");
    let root = td.path().to_path_buf();
    let socket_path = root.join("daemon.sock");
    let listener = bind_listener(&socket_path).expect("bind listener");
    let daemon = thread::spawn(move || {
        let mut harness = Harness::new_with_provider(
            root.join("state"),
            TauDirs {
                config_dir: Some(root.join("config")),
                state_dir: Some(root.join("runtime")),
            },
            echo_runner,
            echo_tools(),
            "s1",
            tau_proto::SessionStartReason::Initial,
            crate::HarnessStorageMode::Durable,
        )
        .expect("harness");
        let _forwarder = ListenerForwarder::spawn(
            listener.try_clone_raw_listener().expect("clone listener"),
            harness.runtime_io.tx.clone(),
        )
        .expect("forward client sockets");
        harness.run_event_loop(Some(2)).expect("serve both UIs");
        harness.shutdown().expect("shut down harness");
    });

    let session_id = tau_proto::SessionId::parse("s1").expect("session id");
    let connect_ui = |name: &str| {
        let mut peer =
            connect_daemon_helper(socket_path.clone(), name, &session_id).expect("admit socket UI");
        peer.send(&HarnessInputMessage::Subscribe(Subscribe {
            historical_selectors: Vec::new(),
            live_selectors: vec![EventSelector::Exact(EventName::UI_CREATE_AGENT_RESULT)],
        }))
        .expect("subscribe to live create results");
        // The correlated reply proves this socket's Subscribe was processed.
        peer.send(&HarnessInputMessage::GetCurrentSession(
            tau_proto::GetCurrentSession {
                request_id: name.to_owned(),
            },
        ))
        .expect("send subscription barrier");
        assert!(matches!(
            recv_reply(&mut peer),
            HarnessOutputMessage::CurrentSessionResult(reply) if reply.request_id == name
        ));
        peer
    };

    let mut requester = connect_ui("socket-requester");
    let mut observer = connect_ui("socket-observer");
    requester
        .send(&HarnessInputMessage::emit(Event::UiCreateAgent(
            tau_proto::UiCreateAgent {
                response_schema: None,
                request_id: "socket-rejection".to_owned(),
                session_id: session_id.clone(),
                role: "missing-role".to_owned(),
                model_override: None,
                effort_override: None,
                metadata: Vec::new(),
                initial_prompt: Some("never admitted".to_owned()),
                literal: false,
                message_class: tau_proto::PromptMessageClass::User,
                originator: tau_proto::PromptOriginator::User,
                ctx_id: Some("socket-prompt".to_owned()),
                parent_agent: None,
                ephemeral: false,
            },
        )))
        .expect("send create request");

    let HarnessOutputMessage::Deliver(delivery) = recv_reply(&mut requester) else {
        panic!("expected directed create result")
    };
    assert!(matches!(
        delivery.into_event(),
        tau_proto::Event::UiCreateAgentResult(tau_proto::UiCreateAgentResult {
            outcome: tau_proto::UiCreateAgentOutcome::Rejected { .. },
            request_id,
            session_id: result_session_id,
        }) if request_id == "socket-rejection" && result_session_id == session_id
    ));

    assert_eq!(
        requester
            .recv_timeout(Duration::from_millis(100))
            .expect("read requester"),
        SocketReceive::Timeout,
        "requester must receive exactly one result"
    );
    assert_eq!(
        observer
            .recv_timeout(Duration::from_millis(100))
            .expect("read observer"),
        SocketReceive::Timeout,
        "subscribed observer must receive no directed result"
    );
    drop(requester);
    drop(observer);
    join_thread_with_timeout(daemon, Duration::from_secs(2)).expect("daemon should stop");
}

/// Ensures pre-resolved entrypoints cannot silently accept the environment
/// bypass and enforce any exact extension allowlist before construction.
#[test]
fn pre_resolved_daemon_rejects_environment_bypass_and_enforces_allowlist() {
    let config = crate::settings::default_config();
    let bypass = ServeOptions::builder()
        .ignore_startup_environment(true)
        .build();
    assert!(validate_pre_resolved_serve_options(&bypass, &config).is_err());

    let mismatch = ServeOptions::builder()
        .allowed_extensions(path_std_collections::BTreeSet::from([
            crate::test_extension_name("not-configured"),
        ]))
        .build();
    let error = validate_pre_resolved_serve_options(&mismatch, &config)
        .expect_err("pre-resolved allowlist mismatch must fail before harness construction");
    assert!(
        error
            .to_string()
            .contains("resolved extensions differ from deterministic allowlist")
    );
}

/// Records one owned shutdown resource's exact drop position.
struct ShutdownDropRecorder {
    /// Step label appended when this owner is dropped.
    step: &'static str,
    /// Shared ordered shutdown trace.
    steps: Arc<Mutex<Vec<&'static str>>>,
}

impl Drop for ShutdownDropRecorder {
    fn drop(&mut self) {
        self.steps
            .lock()
            .expect("shutdown-order trace lock poisoned")
            .push(self.step);
    }
}

/// The shutdown helper joins the forwarder and drops listener ownership before
/// checking retirement, then closes transports even when that check fails.
#[test]
fn listener_retirement_check_precedes_transport_shutdown() {
    let steps = Arc::new(Mutex::new(Vec::new()));
    let forwarder = ShutdownDropRecorder {
        step: "forwarder retired",
        steps: Arc::clone(&steps),
    };
    let listener = ShutdownDropRecorder {
        step: "listener owner dropped",
        steps: Arc::clone(&steps),
    };
    let retirement_steps = Arc::clone(&steps);
    let shutdown_steps = Arc::clone(&steps);

    let error = retire_listener_before_transport_shutdown(
        forwarder,
        listener,
        move || {
            retirement_steps
                .lock()
                .expect("shutdown-order trace lock poisoned")
                .push("listener retirement checked");
            Err(HarnessError::Participant(
                "injected retirement failure".to_owned(),
            ))
        },
        move || {
            shutdown_steps
                .lock()
                .expect("shutdown-order trace lock poisoned")
                .push("transports shut down");
            Ok(())
        },
    )
    .expect_err("injected retirement failure");

    assert!(error.to_string().contains("injected retirement failure"));
    assert_eq!(
        *steps.lock().expect("shutdown-order trace lock poisoned"),
        [
            "forwarder retired",
            "listener owner dropped",
            "listener retirement checked",
            "transports shut down",
        ]
    );
}
