//! Failure cuts that must retire worker-local state and release filesystem
//! locks.

use super::*;
use crate::semantic_persistence::preparation::WorkerCommand;

const TIMEOUT: Duration = Duration::from_secs(2);

fn setup(
    root: &Path,
    backend: &Arc<WriteFaultBackend>,
) -> (Arc<SemanticPersistenceOwner>, SessionStore, usize) {
    let owner = Arc::new(
        SemanticPersistenceOwner::with_test_backend(
            PersistenceCapacity::default(),
            backend.clone(),
        )
        .expect("owner"),
    );
    let baseline = owner.ledger_for_test().1;
    let mut store = SessionStore::open_managed(root, owner.clone()).expect("store");
    for name in ["first", "second"] {
        store
            .prepare_session(name, SessionPreparationMode::New)
            .expect("prepare");
    }
    (owner, store, baseline)
}

fn append(store: &mut SessionStore, name: &str) {
    store
        .append_session_event_at(
            name,
            None,
            loaded_event(name),
            tau_proto::UnixMicros::new(7),
        )
        .expect("admitted");
}

/// An unsyncable complete prefix must not strand a whole shutdown group
/// after a later rollback fails, or turn lost frames into barrier success.
#[test]
fn poisoned_prefix_releases_with_healthy_stream() {
    check_poisoned_prefix(true);
    check_poisoned_prefix(false);
}

fn check_poisoned_prefix(race_release: bool) {
    let root = tempfile::tempdir().expect("root");
    let backend = Arc::new(WriteFaultBackend::new());
    let (owner, mut store, baseline) = setup(root.path(), &backend);
    backend.fail_sync_data.store(true, Ordering::SeqCst);
    append(&mut store, "first");
    assert!(owner.wait_for_failure_for_test(PersistenceFailureKind::Sync, TIMEOUT));

    // Force a touch into local debt before the write, and leave a second
    // command queued with a prerequisite on a later healthy global frame.
    owner.pause_frame_writes_for_test(true);
    backend.hold_writes.store(true, Ordering::SeqCst);
    backend.fail_next_write.store(true, Ordering::SeqCst);
    backend.fail_next_truncate.store(true, Ordering::SeqCst);
    owner.arm_rollback_poison_pause_for_test();
    store
        .append_session_event_at(
            "first",
            None,
            tau_proto::Event::SessionAgentUnloaded(tau_proto::SessionAgentUnloaded {
                session_id: tau_proto::SessionId::parse("first").expect("session"),
                agent_id: tau_proto::AgentId::parse("managed-agent").expect("agent"),
            }),
            tau_proto::UnixMicros::new(8),
        )
        .expect("second frame");
    append(&mut store, "second");
    store.record_session_activity("first").expect("local touch");
    owner.pause_frame_writes_for_test(false);
    backend.wait_until_write_held();
    store
        .record_session_activity("first")
        .expect("queued touch");
    backend.release_writes();
    assert!(owner.wait_for_rollback_poison_pause_for_test(TIMEOUT));
    let syncs = backend.traffic().data_syncs;
    backend.fail_sync_data.store(false, Ordering::SeqCst);
    // Exercise both outcomes of the final prefix sync. In the racing
    // case only the subsequent healthy journal can sync successfully.
    backend
        .fail_next_sync_data
        .store(race_release, Ordering::SeqCst);
    let mut leases = store.managed_persistence_leases("first");
    leases.extend(store.managed_persistence_leases("second"));
    if !race_release {
        owner.drain_operational_status();
        owner.release_rollback_poison_pause_for_test();
        assert_eq!(
            owner.wait_for_latest_durability_for_test(TIMEOUT),
            DurabilityBarrierOutcome::UnavailableOrFailed
        );
        assert!(
            !owner.wait_for_failure_for_test(
                PersistenceFailureKind::Sync,
                Duration::from_millis(100)
            ),
            "neither local nor queued touch should retry against the lost handle"
        );
    }
    let caller = owner.clone();
    let release = thread::spawn(move || caller.release_at_session_shutdown(&leases, TIMEOUT, None));
    if race_release {
        assert!(owner.wait_for_release_command_for_test(TIMEOUT));
        owner.release_rollback_poison_pause_for_test();
    }
    release
        .join()
        .expect("release thread")
        .expect("release group");
    assert_eq!(
        backend.traffic().data_syncs,
        syncs + 2,
        "one final prefix attempt and one healthy journal sync"
    );
    assert_eq!(owner.ledger_for_test(), (0, baseline, 0));
    for session in ["first", "second"] {
        assert!(!crate::session_is_locked(root.path(), session).expect("probe lock"));
    }
    assert_eq!(
        owner.wait_for_latest_durability_for_test(TIMEOUT),
        DurabilityBarrierOutcome::UnavailableOrFailed
    );
}

/// A pending retry blocks the entire Drop drain. If fail-stop races Drop,
/// even a successful in-flight write must not start the next frame.
#[test]
fn drop_stops_at_retry_and_preserves_prior_fail_stop() {
    for fail_stop in [false, true] {
        let root = tempfile::tempdir().expect("root");
        let backend = Arc::new(WriteFaultBackend::new());
        let (owner, mut store, _) = setup(root.path(), &backend);
        let shared = store.managed_persistence_leases("first")[0]
            .identity
            .shared
            .upgrade()
            .expect("owner exists");
        backend.hold_writes.store(true, Ordering::SeqCst);
        backend.fail_writes.store(!fail_stop, Ordering::SeqCst);
        append(&mut store, "first");
        backend.wait_until_write_held();
        append(&mut store, "second");
        if fail_stop {
            owner.fail_stop();
        }
        drop(store);
        drop(owner);
        backend.release_writes();
        let (state, _) = shared
            .wake
            .wait_timeout_while(shared.state.lock().expect("state"), TIMEOUT, |s| {
                !s.worker_exited
            })
            .expect("worker exit");
        assert!(state.worker_exited);
        drop(state);
        assert_eq!(backend.traffic().truncates, usize::from(!fail_stop));
        assert_eq!(
            std::fs::metadata(root.path().join("second/events.cbor"))
                .expect("journal")
                .len(),
            0
        );
        assert!(!crate::session_is_locked(root.path(), "first").expect("probe lock"));
    }
}

/// Fail-stop must disconnect both the active and queued durability waiters
/// even while persistent sync failure prevents the first from completing.
#[test]
fn fail_stop_disconnects_both_barriers() {
    let root = tempfile::tempdir().expect("root");
    let backend = Arc::new(WriteFaultBackend::new());
    let (owner, mut store, _) = setup(root.path(), &backend);
    backend.fail_sync_data.store(true, Ordering::SeqCst);
    append(&mut store, "first");
    assert!(owner.wait_for_failure_for_test(PersistenceFailureKind::Sync, TIMEOUT));
    let shared = store.managed_persistence_leases("first")[0]
        .identity
        .shared
        .upgrade()
        .expect("owner exists");
    let mut state = shared.state.lock().expect("state");
    let receivers = [(); 2].map(|()| {
        let (reply, receive) = mpsc::sync_channel(1);
        state
            .commands
            .push_back(WorkerCommand::DurabilityBarrier { reply });
        receive
    });
    shared.wake.notify_one();
    let (state, _) = shared
        .wake
        .wait_timeout_while(state, TIMEOUT, |s| s.commands.len() == 2)
        .expect("barrier activation");
    assert_eq!(state.commands.len(), 1);
    drop(state);
    owner.fail_stop();
    assert!(owner.wait_for_worker_exit_for_test(TIMEOUT));
    for receiver in receivers {
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
    }
}
