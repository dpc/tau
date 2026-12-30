use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;

use tau_cli_term_raw::{CursorShape, Event, Term};
use tau_harness::runtime_dir::RunningSession;

use super::*;

const TEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Waits for the test driver to release discovery. Dropping the sender on
/// unwind also unblocks discovery before attachment teardown joins it.
fn wait_for_release(release_rx: &Mutex<mpsc::Receiver<()>>) -> io::Result<()> {
    match release_rx
        .lock()
        .expect("release receiver")
        .recv_timeout(TEST_TIMEOUT * 4)
    {
        Ok(()) => Ok(()),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(io::ErrorKind::Interrupted.into()),
        Err(mpsc::RecvTimeoutError::Timeout) => panic!("test did not release discovery"),
    }
}

/// Creates a validated session identifier for focused completion tests.
fn session_id(value: &str) -> SessionId {
    SessionId::parse(value).expect("test session id")
}

/// A deliberately blocked cold discovery must not block completion reads,
/// and repeated demand while it runs must remain one discovery call.
#[test]
fn cold_discovery_is_nonblocking_and_single_flight() {
    let (term, handle, input_tx) =
        Term::new_virtual(80, 24, "> ", Box::new(Vec::<u8>::new()), CursorShape::Bar);
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    let calls = Arc::new(AtomicUsize::new(0));
    let discovery_calls = Arc::clone(&calls);
    let discovery = Arc::new(move || {
        discovery_calls.fetch_add(1, Ordering::AcqRel);
        started_tx.send(()).expect("discovery started");
        wait_for_release(&release_rx)?;
        Ok(RunningSessionSnapshot {
            sessions: vec![RunningSession {
                session_id: session_id("session-one"),
                project_root: PathBuf::from("/work/one"),
            }],
            incomplete_claims: 0,
        })
    });
    let now = Instant::now();
    let completion = SessionCompletion::new_with(
        session_id("current"),
        handle,
        Arc::new(move || now),
        discovery,
    );
    // On assertion failure, disconnect the gate before dropping completion.
    let release_discovery = release_tx;
    let completer = completion.completer();
    let cold_completer = Arc::clone(&completer);
    let (cold_tx, cold_rx) = mpsc::channel();
    let (repeat_tx, repeat_rx) = mpsc::channel();
    let cold_thread = std::thread::spawn(move || {
        if cold_tx.send(cold_completer(&[""]).is_empty()).is_ok()
            && repeat_rx.recv_timeout(TEST_TIMEOUT).is_ok()
        {
            let empty = ["sess", "one"]
                .iter()
                .all(|partial| cold_completer(&[partial]).is_empty());
            let _ = cold_tx.send(empty);
        }
    });

    started_rx
        .recv_timeout(TEST_TIMEOUT)
        .expect("worker entered discovery");
    assert!(
        cold_rx
            .recv_timeout(TEST_TIMEOUT)
            .expect("first completion read returned before discovery finished")
    );
    repeat_tx.send(()).expect("repeat discovery demand");
    assert!(
        cold_rx
            .recv_timeout(TEST_TIMEOUT)
            .expect("repeated completion reads returned before discovery finished")
    );
    cold_thread.join().expect("join cold completion reads");
    assert_eq!(calls.load(Ordering::Acquire), 1);

    release_discovery.send(()).expect("release worker");
    // The raw event read has no deadline. Closing virtual input produces EOF
    // if the refresh never arrives, so the assertion fails instead of hanging.
    let (refresh_tx, refresh_rx) = mpsc::channel();
    let refresh_guard = std::thread::spawn(move || {
        let arrived = refresh_rx.recv_timeout(TEST_TIMEOUT).is_ok();
        drop(input_tx);
        arrived
    });
    let event = term.get_next_event().expect("read completion refresh");
    let _ = refresh_tx.send(());
    assert!(
        refresh_guard.join().expect("join refresh deadline"),
        "completion refresh timed out"
    );
    assert!(matches!(event, Event::CompletionRefresh));
    let items = completer(&["ONE"]);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].value, "session-one");
}

/// Cache policy keeps a last-good snapshot only for the bounded stale
/// window and applies the short retry backoff after top-level failures.
#[test]
fn cache_applies_freshness_backoff_and_stale_cutoff() {
    let start = Instant::now();
    let mut cache = Cache::default();
    cache.record_success(
        start,
        vec![IndexedCompletion {
            item: CompletionItem::new("session-one", "/work/one"),
            lower_value: "session-one".to_owned(),
        }],
    );

    let (fresh, refresh) = cache.read(start + FRESH_TTL);
    assert_eq!(fresh.len(), 1);
    assert!(!refresh);
    let (stale, refresh) = cache.read(start + FRESH_TTL + Duration::from_millis(1));
    assert_eq!(stale.len(), 1);
    assert!(refresh);

    cache.record_failure(start + Duration::from_secs(6));
    let (backed_off, refresh) = cache.read(start + Duration::from_secs(7));
    assert_eq!(backed_off.len(), 1);
    assert!(!refresh);
    let (_, refresh) = cache.read(start + Duration::from_secs(8));
    assert!(refresh);
    let (expired, refresh) = cache.read(start + STALE_TTL + Duration::from_millis(1));
    assert!(expired.is_empty());
    assert!(refresh);
}

/// Successful snapshots replace the whole candidate set and annotate only
/// the exact current session while preserving project paths as
/// descriptions.
#[test]
fn snapshot_conversion_replaces_rows_and_marks_current_session() {
    let current = session_id("current");
    let items = completion_items(
        RunningSessionSnapshot {
            sessions: vec![
                RunningSession {
                    session_id: session_id("current"),
                    project_root: PathBuf::from("/work/current"),
                },
                RunningSession {
                    session_id: session_id("other"),
                    project_root: PathBuf::from("/work/other"),
                },
            ],
            incomplete_claims: 2,
        },
        &current,
    );

    assert_eq!(items[0].item.value, "current");
    assert_eq!(items[0].item.description, "/work/current (current)");
    assert_eq!(items[1].item.value, "other");
    assert_eq!(items[1].item.description, "/work/other");

    let now = Instant::now();
    let mut cache = Cache::default();
    cache.record_success(now, items);
    assert_eq!(cache.read(now).0.len(), 2);
    let later = now + FRESH_TTL;
    cache.record_success(
        later,
        completion_items(
            RunningSessionSnapshot {
                sessions: vec![
                    RunningSession {
                        session_id: current.clone(),
                        project_root: PathBuf::from("/work/current"),
                    },
                    RunningSession {
                        session_id: session_id("new"),
                        project_root: PathBuf::from("/work/new"),
                    },
                ],
                incomplete_claims: 0,
            },
            &current,
        ),
    );
    let (items, _) = cache.read(later);
    let ids: Vec<_> = items.iter().map(|row| row.item.value.as_str()).collect();
    assert_eq!(ids, ["current", "new"]);
}

/// Attachment shutdown during an in-flight scan joins after that bounded
/// scan returns instead of losing its wakeup and blocking forever.
#[test]
fn shutdown_during_discovery_exits_worker_after_result() {
    let (_term, handle, _input_tx) =
        Term::new_virtual(80, 24, "> ", Box::new(Vec::<u8>::new()), CursorShape::Bar);
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    let (shutdown_tx, shutdown_rx) = mpsc::channel();
    let completion = SessionCompletion::new_with_test_hooks(
        session_id("current"),
        handle,
        Arc::new(Instant::now),
        Arc::new(move || {
            started_tx.send(()).expect("discovery started");
            wait_for_release(&release_rx)?;
            Ok(RunningSessionSnapshot {
                sessions: Vec::new(),
                incomplete_claims: 0,
            })
        }),
        WorkerTestHooks {
            after_shutdown_action: Some(Arc::new(move || {
                let _ = shutdown_tx.send(());
            })),
            ..WorkerTestHooks::default()
        },
    );
    let release_discovery = release_tx;
    assert!(completion.completer()(&[""]).is_empty());
    started_rx
        .recv_timeout(TEST_TIMEOUT)
        .expect("worker entered discovery");
    let (dropped_tx, dropped_rx) = mpsc::channel();
    let drop_thread = std::thread::spawn(move || {
        drop(completion);
        let _ = dropped_tx.send(());
    });

    shutdown_rx
        .recv_timeout(TEST_TIMEOUT)
        .expect("shutdown began while discovery was still blocked");
    release_discovery.send(()).expect("release discovery");
    dropped_rx
        .recv_timeout(TEST_TIMEOUT)
        .expect("worker joined after discovery");
    drop_thread.join().expect("join completion drop thread");
}

/// Shutdown must disconnect the sole demand sender before joining when its
/// wakeup is consumed by the worker's post-discovery coalescing drain.
#[test]
fn shutdown_disconnects_demand_before_join_after_wakeup_is_drained() {
    let (_term, handle, _input_tx) =
        Term::new_virtual(80, 24, "> ", Box::new(Vec::<u8>::new()), CursorShape::Bar);
    let (checked_tx, checked_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    let (released_tx, released_rx) = mpsc::channel();
    let (shutdown_action_tx, shutdown_action_rx) = mpsc::channel();
    let completion = SessionCompletion::new_with_test_hooks(
        session_id("current"),
        handle,
        Arc::new(Instant::now),
        Arc::new(|| {
            Ok(RunningSessionSnapshot {
                sessions: Vec::new(),
                incomplete_claims: 0,
            })
        }),
        WorkerTestHooks {
            after_shutdown_check: Some(Arc::new(move || {
                checked_tx.send(()).expect("report shutdown check");
                release_rx
                    .lock()
                    .expect("release receiver")
                    .recv_timeout(Duration::from_secs(1))
                    .expect("release worker drain");
                released_tx.send(()).expect("report worker released");
            })),
            after_shutdown_action: Some(Arc::new(move || {
                shutdown_action_tx.send(()).expect("report shutdown action");
            })),
        },
    );
    assert!(completion.completer()(&[""]).is_empty());
    checked_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("worker reached post-check drain boundary");
    let (dropped_tx, dropped_rx) = mpsc::channel();
    let drop_thread = std::thread::spawn(move || {
        drop(completion);
        dropped_tx.send(()).expect("report dropped");
    });

    shutdown_action_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("shutdown wake attempted");
    release_tx.send(()).expect("release worker drain");
    let released = released_rx.recv_timeout(Duration::from_secs(1));
    let dropped = dropped_rx.recv_timeout(Duration::from_secs(1));
    released.expect("worker accepted drain release");
    dropped.expect("worker joined after draining shutdown wake");
    drop_thread.join().expect("join completion drop thread");
}
