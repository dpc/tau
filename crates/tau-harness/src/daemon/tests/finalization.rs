use std::cell::RefCell;

use tau_core::{Connection, ConnectionOrigin, PendingConnectionMetadata};

use super::*;
use crate::event::SynchronousSink;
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

/// Adds an already-failing runner to the shutdown join set after the loop has
/// exited, so runtime disconnect handling cannot consume its error first.
fn install_failed_runner(harness: &mut Harness) {
    let spawned = spawn_in_process(
        "failed-finalization-runner",
        ClientKind::Tool,
        |_, _| Err(SHUTDOWN_FAILURE.to_owned()),
        &harness.runtime_io.tx,
        &harness.runtime_io.component_ingress_tx,
    )
    .expect("spawn failed runner");
    let connection_id = spawned.connection_id;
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
