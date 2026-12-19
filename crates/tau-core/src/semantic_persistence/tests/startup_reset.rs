//! Selected-session reset tests at the actual worker and ownership boundary.

use super::*;
use crate::SessionStartupAdmission;

pub(super) const SESSION: &str = "managed-session";
const MARKER: &str = "journal-wire-protocol";

/// Creates canonical state through production writers rather than hand-built
/// logs.
pub(super) fn seed(root: &Path, with_agent: bool) {
    let owner = Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("owner"));
    let mut sessions =
        SessionStore::open_managed(root.join("sessions"), owner.clone()).expect("sessions");
    sessions
        .prepare_session(SESSION, SessionPreparationMode::Create)
        .expect("create");
    let mut agents = AgentStore::open_managed(root.join("agents"), owner.clone()).expect("agents");
    if with_agent {
        let id = tau_proto::AgentId::parse("managed-agent").expect("id");
        agents.reserve_new_agent(id.as_str()).expect("reserve");
        agents
            .append_agent_event_at(
                id.as_str(),
                None,
                crate::AgentEventParent::InheritHead,
                started_event(&id),
                tau_proto::UnixMicros::new(7),
            )
            .expect("create agent");
        sessions
            .append_session_event_at(
                SESSION,
                None,
                loaded_event(SESSION),
                tau_proto::UnixMicros::new(8),
            )
            .expect("load agent");
    }
    let mut leases = sessions.managed_persistence_leases(SESSION);
    leases.extend(agents.managed_persistence_leases());
    owner
        .release(&leases, Duration::from_secs(2))
        .expect("release");
}

/// Selects only this session's agents; no global agent enumeration is
/// permitted.
pub(super) fn policy(root: &Path, reset: bool) -> Option<SessionStartupAdmission> {
    Some(SessionStartupAdmission {
        agents_dir: root.join("agents"),
        reset_incompatible: reset,
    })
}

/// Records an explicitly chosen writer revision without modifying event bodies.
fn marker(directory: &Path, major: u32, minor: u32) {
    std::fs::write(
        directory.join(MARKER),
        format!("tau-journal-wire {major}.{minor}\n"),
    )
    .expect("marker");
}

/// Exercises the actual admission boundary, including legacy/no-flag replay and
/// future/malformed refusal, without multiplying unrelated body or lock cases.
#[test]
fn startup_reset_marker_admission_matrix() {
    let current = tau_proto::PROTOCOL_VERSION;
    for (stored, reset, expected) in [
        (
            Some(format!("tau-journal-wire {current}\n")),
            true,
            "resume",
        ),
        (
            Some(format!(
                "tau-journal-wire {}.{}\n",
                current.major,
                current.minor + 1
            )),
            true,
            "resume",
        ),
        (
            Some(format!("tau-journal-wire {}.0\n", current.major - 1)),
            true,
            "reset",
        ),
        (
            Some(format!("tau-journal-wire {}.0\n", current.major - 1)),
            false,
            "error",
        ),
        (
            Some(format!("tau-journal-wire {}.0\n", current.major + 1)),
            true,
            "error",
        ),
        (Some("unknown-marker 0\n".to_owned()), true, "error"),
        (Some("tau-journal-wire broken\n".to_owned()), true, "error"),
        (None, true, "reset"),
        (None, false, "resume"),
    ] {
        let root = tempfile::tempdir().expect("root");
        seed(root.path(), false);
        let directory = root.path().join("sessions").join(SESSION);
        match &stored {
            Some(bytes) => std::fs::write(directory.join(MARKER), bytes).expect("marker"),
            None => std::fs::remove_file(directory.join(MARKER)).expect("legacy"),
        }
        std::fs::write(directory.join("sentinel"), b"old generation").expect("sentinel");
        let owner = Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("owner"));
        let mut store =
            SessionStore::open_managed(root.path().join("sessions"), owner).expect("store");
        let result = store.prepare_session_for_startup(
            SESSION,
            SessionPreparationMode::CreateOrResume,
            policy(root.path(), reset),
        );
        match expected {
            "reset" => {
                assert!(matches!(
                    result.expect("reset"),
                    SessionPreparationStatus::Reset { .. }
                ));
                assert!(!directory.join("sentinel").exists());
            }
            "resume" => assert_eq!(result.expect("resume"), SessionPreparationStatus::Resumed),
            _ => assert!(result.is_err()),
        }
        if expected != "reset" {
            assert_eq!(
                std::fs::read(directory.join("sentinel")).expect("preserved"),
                b"old generation"
            );
            assert_eq!(
                std::fs::read_to_string(directory.join(MARKER)).ok(),
                stored,
                "replay must not launder provenance"
            );
        }
    }
}

/// An older marker authorizes detachment without decoding either old journal;
/// unrelated sessions, shared agent bytes and independent state remain intact.
#[test]
fn startup_reset_skips_old_bodies_and_preserves_shared_state() {
    let root = tempfile::tempdir().expect("root");
    seed(root.path(), true);
    let directory = root.path().join("sessions").join(SESSION);
    marker(&directory, tau_proto::PROTOCOL_VERSION.major - 1, 0);
    let corrupt = b"\xff\xff\xff\xff\xff\xff\xff\xffold body";
    for journal in ["events.cbor", "restore-events.cbor"] {
        std::fs::write(directory.join(journal), corrupt).expect("incompatible body");
    }
    let agent = root.path().join("agents/managed-agent/events.cbor");
    let agent_before = std::fs::read(&agent).expect("agent");
    let independent = [
        "sessions/other/keep",
        "blobs/keep",
        "credentials/keep",
        "config/keep",
        "extensions/keep",
        "providers/keep",
    ];
    for path in independent {
        let path = root.path().join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("parent");
        std::fs::write(path, b"independent").expect("independent");
    }
    let owner = Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("owner"));
    let mut store = SessionStore::open_managed(root.path().join("sessions"), owner).expect("store");
    assert!(matches!(
        store
            .prepare_session_for_startup(
                SESSION,
                SessionPreparationMode::CreateOrResume,
                policy(root.path(), true)
            )
            .expect("reset"),
        SessionPreparationStatus::Reset { .. }
    ));
    assert!(store.session_events(SESSION).expect("fresh").is_empty());
    assert_eq!(std::fs::read(agent).expect("agent unchanged"), agent_before);
    for path in independent {
        assert_eq!(
            std::fs::read(root.path().join(path)).expect("unrelated unchanged"),
            b"independent"
        );
    }
    let detached = std::fs::read_dir(root.path().join(".sessions.cleanup"))
        .expect("staging")
        .next()
        .expect("old generation")
        .expect("entry")
        .path();
    assert_eq!(
        std::fs::read(detached.join("events.cbor")).expect("no decode or repair"),
        corrupt
    );
}

/// Same-major corruption must not be mistaken for an upgrade or be repaired by
/// create-or-existing startup, with or without reset permission.
#[test]
fn startup_reset_does_not_mask_compatible_corruption_or_partial_state() {
    for artifact in ["events.cbor", "restore-events.cbor", "meta.json"] {
        let root = tempfile::tempdir().expect("root");
        seed(root.path(), false);
        let directory = root.path().join("sessions").join(SESSION);
        std::fs::write(directory.join(artifact), b"broken").expect("corrupt");
        let owner = Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("owner"));
        let mut store =
            SessionStore::open_managed(root.path().join("sessions"), owner).expect("store");
        assert!(
            store
                .prepare_session_for_startup(
                    SESSION,
                    SessionPreparationMode::CreateOrResume,
                    policy(root.path(), true)
                )
                .is_err()
        );
        assert_eq!(
            std::fs::read(directory.join(artifact)).expect("preserved"),
            b"broken"
        );
        assert!(!root.path().join(".sessions.cleanup").exists());
    }
}

/// A compatible session's older agent is discovered before agent-tail repair;
/// reset preserves that shared journal, and subsequent explicit import refuses.
#[test]
fn startup_reset_preflights_shared_agents_without_repair_or_deletion() {
    use fs2::FileExt as _;
    let root = tempfile::tempdir().expect("root");
    seed(root.path(), true);
    let agent = root.path().join("agents/managed-agent");
    marker(&agent, tau_proto::PROTOCOL_VERSION.major - 1, 0);
    let mut bytes = std::fs::read(agent.join("events.cbor")).expect("agent");
    bytes.extend_from_slice(b"torn");
    std::fs::write(agent.join("events.cbor"), &bytes).expect("torn tail");
    let busy = OpenOptions::new()
        .read(true)
        .write(true)
        .open(agent.join("lock"))
        .expect("agent lock");
    busy.try_lock_exclusive().expect("another agent owner");
    let owner = Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("owner"));
    let mut store =
        SessionStore::open_managed(root.path().join("sessions"), owner.clone()).expect("sessions");
    assert!(
        store
            .prepare_session_for_startup(
                SESSION,
                SessionPreparationMode::CreateOrResume,
                policy(root.path(), true)
            )
            .is_err()
    );
    assert!(!root.path().join(".sessions.cleanup").exists());
    assert_eq!(
        std::fs::read(agent.join("events.cbor")).expect("busy agent preserved"),
        bytes
    );
    drop(busy);
    assert!(matches!(
        store
            .prepare_session_for_startup(
                SESSION,
                SessionPreparationMode::CreateOrResume,
                policy(root.path(), true)
            )
            .expect("reset"),
        SessionPreparationStatus::Reset { .. }
    ));
    let mut agents = AgentStore::open_managed(root.path().join("agents"), owner).expect("agents");
    assert!(
        agents
            .lock_and_recover_agent("managed-agent")
            .expect_err("incompatible import")
            .to_string()
            .contains("incompatible")
    );
    assert_eq!(
        std::fs::read(agent.join("events.cbor")).expect("unchanged shared history"),
        bytes
    );
}

/// Startup holds each admitted agent's exclusive lock until actual preparation,
/// rather than opening a race between preflight and partial rehydration.
#[test]
fn startup_reset_hands_member_locks_to_agent_preparation() {
    let root = tempfile::tempdir().expect("root");
    seed(root.path(), true);
    let owner = Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("owner"));
    let mut store =
        SessionStore::open_managed(root.path().join("sessions"), owner.clone()).expect("sessions");
    assert_eq!(
        store
            .prepare_session_for_startup(
                SESSION,
                SessionPreparationMode::CreateOrResume,
                policy(root.path(), true)
            )
            .expect("resume"),
        SessionPreparationStatus::Resumed
    );
    assert!(crate::agent_is_locked(&root.path().join("agents"), "managed-agent").expect("lock"));
    let mut agents = AgentStore::open_managed(root.path().join("agents"), owner).expect("agents");
    assert!(
        agents
            .lock_and_recover_agent("managed-agent")
            .expect("consume preflight lock")
            .is_some()
    );
}

/// Reset never overrides a live session owner, even when the old writer is
/// otherwise explicitly reset-eligible.
#[test]
fn startup_reset_respects_busy_session_ownership() {
    use fs2::FileExt as _;
    let root = tempfile::tempdir().expect("root");
    seed(root.path(), false);
    let directory = root.path().join("sessions").join(SESSION);
    marker(&directory, tau_proto::PROTOCOL_VERSION.major - 1, 0);
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .open(directory.join("lock"))
        .expect("lock");
    lock.try_lock_exclusive().expect("own");
    let owner = Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("owner"));
    let mut store =
        SessionStore::open_managed(root.path().join("sessions"), owner).expect("sessions");
    assert!(
        store
            .prepare_session_for_startup(
                SESSION,
                SessionPreparationMode::CreateOrResume,
                policy(root.path(), true)
            )
            .is_err()
    );
    assert!(directory.join("meta.json").is_file());
    assert!(!root.path().join(".sessions.cleanup").exists());
}

/// The shared detach primitive preserves old canonical bytes at every sync cut;
/// retry either resets the still-selected old generation or creates after its
/// completed rename. No cut permits an in-place recursive deletion.
#[test]
fn startup_reset_detach_sync_cuts_are_restartable() {
    use fs2::FileExt as _;
    for cut in 1..=4 {
        let root = tempfile::tempdir().expect("root");
        seed(root.path(), false);
        let sessions = root.path().join("sessions");
        let directory = sessions.join(SESSION);
        marker(&directory, tau_proto::PROTOCOL_VERSION.major - 1, 0);
        std::fs::write(directory.join("sentinel"), b"old generation").expect("sentinel");
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .open(directory.join("lock"))
            .expect("lock");
        lock.try_lock_exclusive().expect("own selected session");
        let metadata = std::fs::symlink_metadata(&directory).expect("identity");
        let id = tau_proto::SessionId::parse(SESSION).expect("id");
        let mut sync_number = 0;
        let result = crate::session_detach::detach_session_dir(
            &sessions,
            &directory,
            &id,
            &metadata,
            &mut |path| {
                sync_number += 1;
                if sync_number == cut {
                    return Err(io::Error::other("injected detach cut"));
                }
                FilesystemBackend.sync_all(&FilesystemBackend.open_directory(path)?)
            },
        );
        assert!(result.and_then(|(_, durability)| durability).is_err());
        assert_eq!(directory.exists(), cut <= 2);
        drop(lock);
        let owner = Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("owner"));
        let mut store = SessionStore::open_managed(&sessions, owner).expect("store");
        let status = store
            .prepare_session_for_startup(
                SESSION,
                SessionPreparationMode::CreateOrResume,
                policy(root.path(), true),
            )
            .expect("retry");
        if cut <= 2 {
            assert!(matches!(status, SessionPreparationStatus::Reset { .. }));
        } else {
            assert_eq!(status, SessionPreparationStatus::Created);
        }
        let staged = std::fs::read_dir(root.path().join(".sessions.cleanup"))
            .expect("staging")
            .collect::<Result<Vec<_>, _>>()
            .expect("entries");
        assert_eq!(staged.len(), 1);
        assert_eq!(
            std::fs::read(staged[0].path().join("sentinel")).expect("old generation preserved"),
            b"old generation"
        );
        assert!(!directory.join("sentinel").exists());
    }
}

/// A failed fresh initialization after durable detach leaves the old bytes
/// staged and refuses a partial new canonical directory on retry.
#[test]
fn startup_reset_failed_fresh_initialization_does_not_revive_old_state() {
    let root = tempfile::tempdir().expect("root");
    seed(root.path(), false);
    let directory = root.path().join("sessions").join(SESSION);
    marker(&directory, tau_proto::PROTOCOL_VERSION.major - 1, 0);
    let backend = Arc::new(WriteFaultBackend::new());
    let owner = Arc::new(
        SemanticPersistenceOwner::with_test_backend(Default::default(), backend.clone())
            .expect("owner"),
    );
    let mut store = SessionStore::open_managed(root.path().join("sessions"), owner).expect("store");
    backend.fail_create_file_call.store(1, Ordering::SeqCst);
    assert!(
        store
            .prepare_session_for_startup(
                SESSION,
                SessionPreparationMode::CreateOrResume,
                policy(root.path(), true)
            )
            .is_err()
    );
    assert!(directory.is_dir());
    assert!(!directory.join("meta.json").exists());
    assert!(root.path().join(".sessions.cleanup").is_dir());
    let owner = Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("retry owner"));
    let mut store =
        SessionStore::open_managed(root.path().join("sessions"), owner).expect("retry store");
    assert!(
        store
            .prepare_session_for_startup(
                SESSION,
                SessionPreparationMode::CreateOrResume,
                policy(root.path(), true)
            )
            .is_err()
    );
}

/// Replacing the selected path during staging must never detach the
/// replacement.
#[test]
fn startup_reset_detach_revalidates_directory_identity() {
    let root = tempfile::tempdir().expect("root");
    seed(root.path(), false);
    let sessions = root.path().join("sessions");
    let directory = sessions.join(SESSION);
    let old = sessions.join("replaced");
    let metadata = std::fs::symlink_metadata(&directory).expect("identity");
    let id = tau_proto::SessionId::parse(SESSION).expect("id");
    let mut replaced = false;
    let result = crate::session_detach::detach_session_dir(
        &sessions,
        &directory,
        &id,
        &metadata,
        &mut |_| {
            if !replaced {
                std::fs::rename(&directory, &old)?;
                std::fs::create_dir(&directory)?;
                std::fs::write(directory.join("sentinel"), b"replacement")?;
                replaced = true;
            }
            Ok(())
        },
    );
    assert!(result.is_err());
    assert_eq!(
        std::fs::read(directory.join("sentinel")).expect("replacement unchanged"),
        b"replacement"
    );
    assert!(old.join("meta.json").is_file());
}

/// Explicit legacy agent import keeps ordinary replay and never stamps an
/// unmarked old journal current merely because it decoded successfully.
#[test]
fn startup_reset_legacy_import_does_not_launder_provenance() {
    let root = tempfile::tempdir().expect("root");
    seed(root.path(), true);
    let directory = root.path().join("agents/managed-agent");
    std::fs::remove_file(directory.join(MARKER)).expect("legacy");
    let owner = Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("owner"));
    let mut agents =
        AgentStore::open_managed(root.path().join("agents"), owner.clone()).expect("agents");
    assert!(
        agents
            .lock_and_recover_agent("managed-agent")
            .expect("legacy import")
            .is_some()
    );
    let id = tau_proto::AgentId::parse("managed-agent").expect("id");
    agents
        .append_agent_event_at(
            id.as_str(),
            None,
            crate::AgentEventParent::InheritHead,
            display_name_event(&id, "new name"),
            tau_proto::UnixMicros::new(9),
        )
        .expect("legacy append");
    owner
        .release(&agents.managed_persistence_leases(), Duration::from_secs(2))
        .expect("release");
    assert!(!directory.join(MARKER).exists());
}

/// Default resume keeps unavailable membership and restores healthy agents,
/// rather than turning the optional destructive policy into stricter defaults.
#[test]
fn startup_reset_disabled_preserves_partial_member_restoration() {
    let root = tempfile::tempdir().expect("root");
    seed(root.path(), true);
    let sessions = root.path().join("sessions");
    let owner = Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("owner"));
    let mut store = SessionStore::open_managed(&sessions, owner.clone()).expect("sessions");
    store
        .prepare_session(SESSION, SessionPreparationMode::Resume)
        .expect("seed resume");
    let mut missing = loaded_event(SESSION);
    if let tau_proto::Event::SessionAgentLoaded(loaded) = &mut missing {
        loaded.agent_id = tau_proto::AgentId::parse("missing-member").expect("id");
    }
    store
        .append_session_event_at(SESSION, None, missing, tau_proto::UnixMicros::new(10))
        .expect("retain missing member");
    owner
        .release(
            &store.managed_persistence_leases(SESSION),
            Duration::from_secs(2),
        )
        .expect("release");
    let owner = Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("restart"));
    let mut store = SessionStore::open_managed(&sessions, owner.clone()).expect("sessions");
    assert_eq!(
        store
            .prepare_session_for_startup(
                SESSION,
                SessionPreparationMode::CreateOrResume,
                policy(root.path(), false)
            )
            .expect("ordinary partial resume"),
        SessionPreparationStatus::Resumed
    );
    let mut agents = AgentStore::open_managed(root.path().join("agents"), owner).expect("agents");
    assert!(agents.lock_and_recover_agent("missing-member").is_err());
    assert!(
        agents
            .lock_and_recover_agent("managed-agent")
            .expect("healthy member")
            .is_some()
    );
    assert_eq!(
        store
            .load_session(SESSION)
            .expect("session")
            .expect("membership")
            .loaded_agents()
            .len(),
        2
    );
    assert!(!root.path().join(".sessions.cleanup").exists());
}

/// Ordinary no-flag startup may defer a busy member, but its read-only role
/// inspection must still reject incompatible provenance before body decoding.
#[test]
fn startup_reset_disabled_busy_member_read_only_probe_admits_provenance() {
    use fs2::FileExt as _;
    let root = tempfile::tempdir().expect("root");
    seed(root.path(), true);
    let directory = root.path().join("agents/managed-agent");
    marker(&directory, tau_proto::PROTOCOL_VERSION.major - 1, 0);
    std::fs::write(directory.join("events.cbor"), b"incompatible body").expect("body");
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .open(directory.join("lock"))
        .expect("lock");
    lock.try_lock_exclusive().expect("busy member");
    let owner = Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("owner"));
    let mut sessions =
        SessionStore::open_managed(root.path().join("sessions"), owner.clone()).expect("sessions");
    assert_eq!(
        sessions
            .prepare_session_for_startup(
                SESSION,
                SessionPreparationMode::CreateOrResume,
                policy(root.path(), false)
            )
            .expect("busy member does not abort default startup"),
        SessionPreparationStatus::Resumed
    );
    let agents = AgentStore::open_managed(root.path().join("agents"), owner).expect("agents");
    assert!(
        agents
            .agent_events("managed-agent")
            .expect_err("read-only admission")
            .to_string()
            .contains("incompatible")
    );
    assert_eq!(
        std::fs::read(directory.join("events.cbor")).expect("unmodified"),
        b"incompatible body"
    );
}

/// New-agent adoption must never follow a preexisting pending-file symlink,
/// even though the directory does not yet contain a canonical journal.
#[cfg(unix)]
#[test]
fn startup_reset_provenance_publication_preserves_pending_symlink_target() {
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    let root = tempfile::tempdir().expect("root");
    let directory = root.path().join("agents/adopted-agent");
    std::fs::create_dir_all(&directory).expect("adoptable directory");
    let target = root.path().join("independent-state");
    std::fs::write(&target, b"must survive").expect("target");
    std::fs::set_permissions(&target, Permissions::from_mode(0o644)).expect("permissions");
    let pending = directory.join("journal-wire-protocol.pending");
    symlink(&target, &pending).expect("pending symlink");
    let owner = Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("owner"));
    let mut agents =
        AgentStore::open_managed(root.path().join("agents"), owner.clone()).expect("agents");
    let id = tau_proto::AgentId::parse("adopted-agent").expect("id");
    agents.reserve_new_agent(id.as_str()).expect("reserve");
    agents
        .append_agent_event_at(
            id.as_str(),
            None,
            crate::AgentEventParent::InheritHead,
            started_event(&id),
            tau_proto::UnixMicros::new(7),
        )
        .expect("append");
    owner
        .release(&agents.managed_persistence_leases(), Duration::from_secs(2))
        .expect("complete creation");
    assert_eq!(
        std::fs::read(&target).expect("preserved target"),
        b"must survive"
    );
    assert_eq!(
        std::fs::metadata(&target)
            .expect("permissions")
            .permissions()
            .mode()
            & 0o777,
        0o644
    );
    assert!(
        std::fs::symlink_metadata(pending)
            .expect("preserved symlink")
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        std::fs::read_to_string(directory.join(MARKER)).expect("canonical provenance"),
        format!("tau-journal-wire {}\n", tau_proto::PROTOCOL_VERSION)
    );
}

/// A descriptor opened before reset must not authorize replay of the
/// replacement.
#[cfg(unix)]
#[test]
fn stale_session_lock_after_reset() {
    check_replacement(SessionPreparationMode::Resume, true);
}

/// Retention and ordinary creation can replace the directory even without
/// reset.
#[cfg(unix)]
#[test]
fn stale_session_lock_after_retention_and_create() {
    check_replacement(SessionPreparationMode::CreateOrResume, false);
}

#[cfg(unix)]
fn check_replacement(mode: SessionPreparationMode, reset: bool) {
    let root = tempfile::tempdir().expect("root");
    seed(root.path(), false);
    let sessions = root.path().join("sessions");
    if reset {
        marker(
            &sessions.join(SESSION),
            tau_proto::PROTOCOL_VERSION.major - 1,
            0,
        );
    }
    let (tx, rx) = mpsc::channel();
    let path = root.path().to_owned();
    let mut stale = before_lock_store(&sessions, move || {
        let sessions = path.join("sessions");
        let owner = Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("winner"));
        let mut store = SessionStore::open_managed(&sessions, owner.clone()).expect("sessions");
        if reset {
            assert!(matches!(
                store
                    .prepare_session_for_startup(
                        SESSION,
                        SessionPreparationMode::CreateOrResume,
                        policy(&path, true)
                    )
                    .expect("reset"),
                SessionPreparationStatus::Reset { .. }
            ));
        } else {
            detach(&sessions);
            store
                .prepare_session(SESSION, SessionPreparationMode::Create)
                .expect("replacement");
        }
        tx.send((owner, store)).expect("keep replacement locked");
    });
    let result = stale.prepare_session_for_startup(SESSION, mode, policy(root.path(), false));
    let (owner, mut winner) = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("replacement");
    assert!(
        matches!(
            result,
            Err(crate::SessionStoreError::Persistence(
                crate::PersistenceAdmissionError::Lifecycle(ref reason)
            )) if reason.contains("ownership changed")
        ),
        "{result:?}"
    );
    assert!(stale.managed_persistence_leases(SESSION).is_empty());

    winner
        .append_session_event_at(
            SESSION,
            None,
            loaded_event(SESSION),
            tau_proto::UnixMicros::new(10),
        )
        .expect("winner append");
    owner
        .release(
            &winner.managed_persistence_leases(SESSION),
            Duration::from_secs(2),
        )
        .expect("release");
    let restart = Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("restart"));
    let mut cold = SessionStore::open_managed(&sessions, restart).expect("sessions");
    cold.prepare_session(SESSION, SessionPreparationMode::Resume)
        .expect("cold resume");
    assert_eq!(cold.session_events(SESSION).expect("replay").len(), 1);
}

/// Absence after detach remains distinct from a competing generation.
#[cfg(unix)]
#[test]
fn stale_session_lock_after_retention_without_replacement() {
    let root = tempfile::tempdir().expect("root");
    seed(root.path(), false);
    let sessions = root.path().join("sessions");
    let mut stale = before_lock_store(&sessions.clone(), move || detach(&sessions));
    assert!(matches!(
        stale.prepare_session(SESSION, SessionPreparationMode::Resume),
        Err(crate::SessionStoreError::SessionNotFound { .. })
    ));
    assert!(stale.managed_persistence_leases(SESSION).is_empty());
}

#[cfg(unix)]
fn before_lock_store(sessions: &Path, hook: impl FnOnce() + Send + 'static) -> SessionStore {
    let backend = Arc::new(WriteFaultBackend::new());
    *backend.before_lock.lock().expect("hook") = Some(Box::new(hook));
    let owner =
        SemanticPersistenceOwner::with_test_backend(Default::default(), backend).expect("owner");
    SessionStore::open_managed(sessions, Arc::new(owner)).expect("sessions")
}

#[cfg(unix)]
fn detach(sessions: &Path) {
    let directory = sessions.join(SESSION);
    let lock = File::open(directory.join("lock")).expect("lock");
    FilesystemBackend
        .try_lock(&lock)
        .expect("retention ownership");
    let (detached, durability) = crate::session_detach::detach_session_dir(
        sessions,
        &directory,
        &tau_proto::SessionId::parse(SESSION).expect("session"),
        &directory.metadata().expect("identity"),
        &mut |path| File::open(path)?.sync_all(),
    )
    .expect("detach");
    durability.expect("sync detach");
    std::fs::remove_dir_all(detached).expect("delete detached session");
}
