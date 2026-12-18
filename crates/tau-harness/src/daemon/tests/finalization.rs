use std::cell::RefCell;

use tau_core::{Connection, ConnectionOrigin, PendingConnectionMetadata};

use super::*;
use crate::event::{ChannelSink, SynchronousSink};
use crate::extension::{ExtensionEntry, ExtensionState, spawn_in_process};

const SHUTDOWN_FAILURE: &str = "injected in-process shutdown failure";

/// One-shot, thread-local injection at the completed-loop boundary.
type FinalizationHook =
    Box<dyn FnOnce(&mut Harness, Result<(), HarnessError>) -> Result<(), HarnessError>>;

thread_local! {
    static FINALIZATION_HOOK: RefCell<Option<FinalizationHook>> = RefCell::new(None);
}

/// Leaves normal daemon tests untouched and consumes only this thread's
/// fixture.
pub(in crate::daemon) fn inject_outcomes(
    harness: &mut Harness,
    result: Result<(), HarnessError>,
) -> Result<(), HarnessError> {
    let hook = FINALIZATION_HOOK.with_borrow_mut(Option::take);
    match hook {
        Some(hook) => hook(harness, result),
        None => result,
    }
}

/// Both affected APIs must report shutdown-only failure, retain the original
/// loop error, and retire the listener before attempting shutdown in all four
/// outcome combinations. A failed in-process runner exercises real shutdown
/// error handling without replacing shutdown or waiting for a release deadline.
#[test]
fn daemon_finalization_preserves_loop_error_and_reports_shutdown_failure() {
    for echo in [false, true] {
        for loop_fails in [false, true] {
            for shutdown_fails in [false, true] {
                check_outcomes(echo, loop_fails, shutdown_fails);
            }
        }
    }
}

fn check_outcomes(echo: bool, loop_fails: bool, shutdown_fails: bool) {
    let temp = TempDir::new().expect("tempdir");
    let socket = temp.path().join("daemon.sock");
    let config_dir = temp.path().join("config");
    fs::create_dir_all(&config_dir).expect("config directory");
    let disabled_extensions = crate::settings::builtin_extensions()
        .into_iter()
        .map(|extension| format!("  {}: {{ enable: false }}\n", extension.name))
        .collect::<String>();
    fs::write(
        config_dir.join("harness.yaml"),
        format!("extensions:\n{disabled_extensions}"),
    )
    .expect("disable external extensions");

    let shutdown_observed = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&shutdown_observed);
    let retired_socket = socket.clone();
    FINALIZATION_HOOK.with_borrow_mut(|slot| {
        assert!(slot.is_none(), "previous hook must have been consumed");
        *slot = Some(Box::new(move |harness, loop_result| {
            loop_result.expect("zero-client loop exits normally");
            let observer_id = crate::test_connection_id("finalization-observer");
            harness.runtime_io.bus.connect(Connection::new(
                PendingConnectionMetadata {
                    id: Some(observer_id.clone()),
                    name: crate::test_extension_name("finalization-observer"),
                    kind: ClientKind::Core,
                    origin: ConnectionOrigin::InMemory,
                },
                Box::new(SynchronousSink::new(move |routed| {
                    if let HarnessOutputMessage::Deliver(delivery) = routed.frame
                        && matches!(delivery.event(), Event::SessionShutdown(_))
                    {
                        assert!(!retired_socket.exists(), "listener retires before shutdown");
                        observed.fetch_add(1, Ordering::SeqCst);
                    }
                })),
            ));
            harness
                .runtime_io
                .bus
                .set_subscriptions(
                    &observer_id,
                    Vec::new(),
                    vec![EventSelector::Exact(EventName::SESSION_SHUTDOWN)],
                )
                .expect("subscribe to shutdown");
            if shutdown_fails {
                install_failed_runner(harness);
            }
            if loop_fails {
                Err(HarnessError::Participant(
                    "original loop failure".to_owned(),
                ))
            } else {
                Ok(())
            }
        }));
    });

    let options = ServeOptions {
        max_clients: Some(0),
        dirs: Some(TauDirs {
            config_dir: Some(config_dir),
            state_dir: Some(temp.path().join("runtime")),
        }),
        ignore_startup_environment: !echo,
        allowed_extensions: (!echo).then(Default::default),
        ..Default::default()
    };
    let result = if echo {
        run_daemon_with_echo(&socket, temp.path().join("state"), "finalization", options)
    } else {
        run_daemon_with_internal_tools(
            &socket,
            temp.path().join("state"),
            "finalization",
            options,
            Vec::new(),
        )
    };
    assert!(
        FINALIZATION_HOOK.with_borrow(|slot| slot.is_none()),
        "daemon must reach finalization: {result:?}"
    );
    assert_eq!(shutdown_observed.load(Ordering::SeqCst), 1);
    assert!(!socket.exists());
    match (loop_fails, shutdown_fails) {
        (true, _) => assert!(
            matches!(result, Err(HarnessError::Participant(message)) if message == "original loop failure"),
            "loop error must win (echo={echo}, shutdown_fails={shutdown_fails})"
        ),
        (false, true) => assert!(
            matches!(result, Err(HarnessError::Participant(message)) if message == SHUTDOWN_FAILURE),
            "real shutdown runner error must reach the API (echo={echo})"
        ),
        (false, false) => result.expect("successful loop and shutdown"),
    }
}

type ForwarderHook = Box<dyn FnOnce(&mut Harness)>;
thread_local! {
    static BEFORE_FORWARDER: RefCell<Option<ForwarderHook>> = RefCell::new(None);
    pub(in crate::daemon) static FAIL_FORWARDER_SPAWN: std::cell::Cell<bool> = const {std::cell::Cell::new(false)};
}

pub(in crate::daemon) fn before_forwarder(harness: &mut Harness) {
    if let Some(hook) = BEFORE_FORWARDER.with_borrow_mut(Option::take) {
        hook(harness);
    }
}

/// Hold the persistence owner alive across an immediate retry: dropping the
/// last owner instead of explicitly releasing its leases cannot pass this test.
#[test]
fn failed_accept_forwarder_retires_listener_joins_runner_and_releases_storage() {
    let temp = TempDir::new().expect("tempdir");
    let socket = temp.path().join("daemon.sock");
    let state = temp.path().join("state");
    let retired_socket = socket.clone();
    let (owner_tx, owner_rx) = mpsc::channel();
    let (ended_tx, ended_rx) = mpsc::channel();
    BEFORE_FORWARDER.with_borrow_mut(|slot| {
        *slot = Some(Box::new(move |harness| {
            owner_tx
                .send(
                    harness
                        .session_runtime
                        .persistence_owner
                        .clone()
                        .expect("durable owner"),
                )
                .expect("report completion");
            install_runner(harness, move |mut reader, _| {
                let mut frames = Vec::new();
                reader.read_to_end(&mut frames).expect("runner EOF");
                ended_tx
                    .send((retired_socket.exists(), frames))
                    .expect("report completion");
                Err(SHUTDOWN_FAILURE.to_owned())
            });
            FAIL_FORWARDER_SPAWN.set(true);
        }));
    });
    let run = |session_status| {
        run_daemon_with_echo(
            &socket,
            &state,
            "startup",
            ServeOptions {
                session_status,
                max_clients: Some(0),
                ..Default::default()
            },
        )
    };
    assert!(
        matches!(run(SessionLaunchStatus::New), Err(HarnessError::Io(error)) if error.to_string() == "forwarder failed")
    );
    let owner = owner_rx.try_recv().expect("forwarder reached");
    let (still_listening, frames) = ended_rx
        .try_recv()
        .expect("runner returned before startup failure");
    assert!(!still_listening);
    assert!(frames.is_empty(), "no synthetic lifecycle frames");
    run(SessionLaunchStatus::Resumed).expect("immediate listener and durable session reuse");
    drop(owner);
}

/// Adds an already-failing runner to the shutdown join set after the loop has
/// exited, so runtime disconnect handling cannot consume its error first.
fn install_failed_runner(harness: &mut Harness) {
    install_runner(harness, |_, _| Err(SHUTDOWN_FAILURE.to_owned()));
}

fn install_runner(
    harness: &mut Harness,
    run: impl FnOnce(UnixStream, UnixStream) -> Result<(), String> + Send + 'static,
) {
    let spawned = spawn_in_process(
        "failed-finalization-runner",
        ClientKind::Tool,
        run,
        &harness.runtime_io.tx,
        &harness.runtime_io.component_ingress_tx,
    )
    .expect("spawn failed runner");
    let connection_id = spawned.connection_id;
    let sink = ChannelSink::new(
        &spawned.writer_tx,
        harness.runtime_io.event_log.clone(),
        harness.runtime_io.tx.clone(),
        connection_id.clone(),
    )
    .expect("runner cursor");
    harness.runtime_io.bus.connect(Connection::new(
        PendingConnectionMetadata {
            id: Some(connection_id.clone()),
            name: crate::test_extension_name("failed-finalization-runner"),
            kind: ClientKind::Tool,
            origin: ConnectionOrigin::InMemory,
        },
        Box::new(sink),
    ));
    harness
        .runtime_io
        .bus
        .set_subscriptions(
            &connection_id,
            Vec::new(),
            vec![EventSelector::Exact(EventName::SESSION_SHUTDOWN)],
        )
        .expect("shutdown subscription");
    harness.extensions.order.push(connection_id.clone());
    harness.extensions.entries.insert(
        connection_id.clone(),
        ExtensionEntry {
            name: crate::test_extension_name("failed-finalization-runner"),
            instance_id: 999.into(),
            connection_id,
            kind: ClientKind::Tool,
            peer_capabilities: Default::default(),
            build_identity: None,
            tool_prefix: None,
            require: false,
            respawn_allowed: false,
            pid: Some(std::process::id()),
            in_process_thread: Some(spawned.thread),
            supervised_config: None,
            secrets: Default::default(),
            absent_optional_secrets: Default::default(),
            restart_attempt: 0,
            state: ExtensionState::Disconnected,
            protocol_io: spawned.protocol_io,
        },
    );
}
