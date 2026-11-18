//! Optional timer-clock evidence at the final shutdown cut.

use super::*;
use crate::{PersistenceAdmissionError, SessionStartupAdmission};

/// A recorded stop is not proof of successful release. The next run can use
/// the clock once even if final release validation missed its deadline.
#[test]
fn timer_stop_survives_expiry_after_handles_drop() {
    let root = tempfile::tempdir().expect("session root");
    let sessions = root.path().join("sessions");
    let open = || {
        let owner = Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("owner"));
        let store = SessionStore::open_managed(&sessions, owner.clone()).expect("store");
        (owner, store)
    };
    let (owner, mut store) = open();
    let id = tau_proto::SessionId::parse("timer-session").expect("session id");
    store
        .prepare_session(id.as_str(), SessionPreparationMode::Create)
        .expect("prepare");
    let leases = store.managed_persistence_leases(id.as_str());
    let clock = tau_proto::UnixMicros::new(42);
    owner.arm_preparation_pause_for_test(PreparationPauseCut::ReleaseHandlesDropped);
    let caller = owner.clone();
    let release = thread::spawn(move || {
        caller.release_at_session_shutdown(&leases, Duration::from_secs(1), Some(clock))
    });
    assert!(owner.wait_for_preparation_pause_for_test(Duration::from_secs(2)));
    let result = release.join().expect("release thread");
    owner.release_preparation_pause_for_test();
    assert!(
        matches!(result, Err(PersistenceAdmissionError::Lifecycle(reason)) if reason.contains("deadline"))
    );
    drop(store);
    drop(owner);
    let (_owner, mut resumed) = open();
    resumed
        .prepare_session_for_startup(
            id.as_str(),
            SessionPreparationMode::Resume,
            Some(SessionStartupAdmission {
                agents_dir: root.path().join("agents"),
                reset_incompatible: false,
            }),
        )
        .expect("resume");
    assert_eq!(resumed.previous_timer_stop(&id), Some(clock));
    assert!(!sessions.join(id.as_str()).join("timer-clean-stop").exists());
}
