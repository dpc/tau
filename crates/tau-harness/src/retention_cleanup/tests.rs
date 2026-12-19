use std::io as path_std_io;
use std::sync::mpsc;
use std::time::{Duration, SystemTime};

use tau_core::{AgentEventParent, AgentStore, SessionStore};
use tau_proto::{AgentId, Event, SessionAgentLoaded, SessionId, UnixMicros};
use tempfile::TempDir;

use crate::blob_store::BlobStore;
use crate::event::{HarnessCommand, HarnessEvent};

/// A persistent harness with both journal domains ephemeral still cleans shared
/// blobs while leaving durable session and agent trees untouched.
#[test]
fn blob_cleanup_runs_with_ephemeral_session_and_agent_persistence() {
    let temp = TempDir::new().expect("temp state");
    seed_agent_and_session(&temp);
    let mut store = BlobStore::new(temp.path());
    let tau_proto::BlobValue::Upload { upload } = store
        .execute(
            "tool/session",
            "connection",
            tau_proto::BlobOp::Begin {
                identity: tau_proto::BlobIdentity::metadata(None, None).expect("metadata"),
                size: tau_proto::BlobSize::new(0).expect("size"),
            },
            1,
        )
        .expect("begin empty original")
    else {
        panic!("upload response")
    };
    let tau_proto::BlobValue::Descriptor(descriptor) = store
        .execute(
            "tool/session",
            "connection",
            tau_proto::BlobOp::Finalize { upload },
            1,
        )
        .expect("publish empty original")
    else {
        panic!("descriptor response")
    };
    let mut cleanup = super::RetentionCleanup {
        harness_tx: mpsc::channel().0,
        memory_only: false,
        local_blobs: false,
        blob_retention: Some(Duration::from_secs(1)),
        state_dir: temp.path().to_path_buf(),
        sessions_dir: temp.path().join("sessions"),
        session_persistence: tau_core::SessionPersistenceMode::Ephemeral,
        agent_persistence: tau_core::AgentPersistenceMode::Ephemeral,
        current_session: "current".parse().expect("session"),
        session_retention: Some(Duration::from_secs(1)),
        agent_retention: Some(Duration::from_secs(1)),
        diagnostic_retention: None,
    };
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(100);
    super::run_retention_cleanup(cleanup.clone(), now);
    assert_eq!(
        store.execute(
            "tool/session",
            "connection",
            tau_proto::BlobOp::Stat {
                key: descriptor.key.clone()
            },
            100
        ),
        Ok(tau_proto::BlobValue::Descriptor(descriptor.clone()))
    );
    cleanup.local_blobs = true;
    super::run_retention_cleanup(cleanup, now);
    assert_eq!(
        store.execute(
            "tool/session",
            "connection",
            tau_proto::BlobOp::Stat {
                key: descriptor.key
            },
            100
        ),
        Err(tau_proto::BlobError::Unavailable)
    );
    assert!(temp.path().join("sessions/owner-session").exists());
    assert!(temp.path().join("agents/owned-agent").exists());
}

/// Blob corruption produces one bounded internal warning command carrying
/// only aggregate counts, rather than a notice per private receipt.
#[test]
fn blob_cleanup_aggregates_preserved_receipts() {
    let temp = TempDir::new().expect("temp state");
    let operation = temp.path().join("blobs/operations/corrupt");
    std::fs::create_dir_all(&operation).expect("operation directory");
    std::fs::create_dir_all(temp.path().join("blobs/blake3")).expect("object directory");
    std::fs::create_dir_all(temp.path().join("blobs/.cleanup")).expect("cleanup directory");
    let receipt = operation.join("receipt.json");
    std::fs::write(&receipt, b"{broken").expect("corrupt receipt");
    let other = operation.with_file_name("other");
    std::fs::create_dir(&other).expect("second operation");
    std::fs::write(other.join("receipt.json"), b"{").expect("second corrupt receipt");
    let (tx, rx) = mpsc::channel();

    super::run_retention_cleanup(
        super::RetentionCleanup {
            harness_tx: tx,
            memory_only: false,
            local_blobs: true,
            blob_retention: None,
            state_dir: temp.path().to_path_buf(),
            sessions_dir: temp.path().join("sessions"),
            session_persistence: tau_core::SessionPersistenceMode::Ephemeral,
            agent_persistence: tau_core::AgentPersistenceMode::Ephemeral,
            current_session: "current".parse().expect("session"),
            session_retention: None,
            agent_retention: None,
            diagnostic_retention: None,
        },
        SystemTime::UNIX_EPOCH + Duration::from_secs(100),
    );

    let HarnessEvent::Command(HarnessCommand::BlobCleanupCorruption(report)) =
        rx.try_recv().expect("corruption warning command")
    else {
        panic!("blob cleanup warning");
    };
    assert_eq!(
        report.to_string(),
        "shared blob cleanup completed with preserved entries; skipped transfer bookkeeping: 2"
    );
    assert!(
        temp.path()
            .join("blobs/operations/corrupt/receipt.json")
            .exists()
    );
    assert!(rx.try_recv().is_err());
}

fn seed_agent_and_session(temp: &TempDir) -> AgentId {
    let agent_id = AgentId::parse("owned-agent").expect("agent id");
    let mut agents = AgentStore::open_fixture(temp.path().join("agents")).expect("agent store");
    agents
        .append_agent_event_at(
            agent_id.as_str(),
            None,
            AgentEventParent::InheritHead,
            Event::AgentStarted(tau_proto::AgentStarted {
                creator: Some(tau_proto::AgentCreator::default()),
                agent_id: agent_id.clone(),
                parent_agent: None,
                role: "test".to_owned(),
                display_name: None,
                metadata: Vec::new(),
                ephemeral: false,
            }),
            UnixMicros::new(1),
        )
        .expect("append agent");
    drop(agents);
    let session_id = SessionId::parse("owner-session").expect("session id");
    let mut sessions =
        SessionStore::open_fixture(temp.path().join("sessions")).expect("session store");
    sessions
        .append_session_event(
            session_id.as_str(),
            None,
            Event::SessionAgentLoaded(SessionAgentLoaded {
                main: false,
                agent_initialization_id: tau_proto::AgentInitializationId::parse("init")
                    .expect("initialization id"),
                session_id: session_id.clone(),
                agent_id: agent_id.clone(),
                ephemeral: false,
            }),
        )
        .expect("append membership");
    drop(sessions);
    std::fs::write(
        temp.path().join("sessions/owner-session/meta.json"),
        serde_json::to_vec(&tau_core::SessionMeta {
            created_at: 1,
            last_touched: 1,
        })
        .expect("meta"),
    )
    .expect("age session");
    agent_id
}

/// Session cleanup removes the last ownership edge before the same pass decides
/// that the old agent is an orphan.
#[test]
fn session_deletion_precedes_agent_reference_authority() {
    let temp = TempDir::new().expect("temp state");
    let agent_id = seed_agent_and_session(&temp);
    super::run_retention_cleanup(
        super::RetentionCleanup {
            harness_tx: mpsc::channel().0,
            memory_only: false,
            local_blobs: true,
            blob_retention: None,
            state_dir: temp.path().to_path_buf(),
            sessions_dir: temp.path().join("sessions"),
            session_persistence: tau_core::SessionPersistenceMode::Durable,
            agent_persistence: tau_core::AgentPersistenceMode::Durable,
            current_session: SessionId::parse("current").expect("session id"),
            session_retention: Some(Duration::from_secs(1)),
            agent_retention: Some(Duration::from_secs(1)),
            diagnostic_retention: None,
        },
        SystemTime::now() + Duration::from_secs(60),
    );

    assert!(!temp.path().join("sessions/owner-session").exists());
    assert!(!temp.path().join("agents/owned-agent").exists());
    assert!(tau_core::retired_agent_tombstone(&temp.path().join("agents"), &agent_id).exists());
}

/// A disabled agent policy makes no new eligibility decision.
#[test]
fn disabled_agent_policy_preserves_live_agent_tree() {
    let temp = TempDir::new().expect("temp state");
    seed_agent_and_session(&temp);
    let detached_agent = temp.path().join(".agents.cleanup/stale");
    let detached_session = temp.path().join(".sessions.cleanup/stale");
    std::fs::create_dir_all(&detached_agent).expect("detached agent staging");
    std::fs::create_dir_all(&detached_session).expect("detached session staging");
    super::run_retention_cleanup(
        super::RetentionCleanup {
            harness_tx: mpsc::channel().0,
            memory_only: false,
            local_blobs: true,
            blob_retention: None,
            state_dir: temp.path().to_path_buf(),
            sessions_dir: temp.path().join("sessions"),
            session_persistence: tau_core::SessionPersistenceMode::Durable,
            agent_persistence: tau_core::AgentPersistenceMode::Durable,
            current_session: SessionId::parse("current").expect("session id"),
            session_retention: None,
            agent_retention: None,
            diagnostic_retention: None,
        },
        SystemTime::now() + Duration::from_secs(60),
    );

    assert!(temp.path().join("agents/owned-agent").exists());
    assert!(!detached_agent.exists());
    assert!(!detached_session.exists());
}

fn durable_cleanup(temp: &TempDir) -> super::RetentionCleanup {
    super::RetentionCleanup {
        harness_tx: mpsc::channel().0,
        memory_only: false,
        local_blobs: true,
        blob_retention: None,
        state_dir: temp.path().to_path_buf(),
        sessions_dir: temp.path().join("sessions"),
        session_persistence: tau_core::SessionPersistenceMode::Durable,
        agent_persistence: tau_core::AgentPersistenceMode::Durable,
        current_session: SessionId::parse("current").expect("session id"),
        session_retention: Some(Duration::from_secs(1)),
        agent_retention: Some(Duration::from_secs(1)),
        diagnostic_retention: None,
    }
}

fn interrupt_session_detach(cleanup: super::RetentionCleanup, now: SystemTime) {
    let mut sync_calls = 0;

    super::run_retention_cleanup_with_session_cleanup(
        cleanup,
        now,
        |sessions_dir, retention, protected, now| {
            crate::session_cleanup::cleanup_old_sessions_with_hooks(
                sessions_dir,
                retention,
                protected,
                now.duration_since(SystemTime::UNIX_EPOCH)
                    .expect("post-epoch clock")
                    .as_secs(),
                |path| std::fs::remove_dir_all(path),
                |_| {},
                |path| {
                    sync_calls += 1;
                    if sync_calls == 4 {
                        Err(path_std_io::Error::other(
                            "injected post-rename source-parent sync failure",
                        ))
                    } else {
                        crate::retention_fs::sync_directory(path)
                    }
                },
            )
        },
    );
}

/// A session detached without a durable source-parent boundary cannot disappear
/// from agent reference authority until a later startup finalizes that detach.
#[test]
fn uncertain_session_detach_suppresses_agent_deletion_until_restart_finalization() {
    check_interrupted_detach(interrupt_session_detach);
}

/// Another process can detach a session after this pass finalized staging
/// without reporting its sync failure to this pass.
#[test]
fn concurrent_session_detach_blocks_retirement_until_finalization() {
    check_interrupted_detach(|cleanup, now| {
        super::run_retention_cleanup_with_session_cleanup(cleanup.clone(), now, |_, _, _, _| {
            interrupt_session_detach(cleanup.clone(), now);
            super::SessionCleanupSummary::default()
        });
    });
}

fn check_interrupted_detach(interrupt: impl FnOnce(super::RetentionCleanup, SystemTime)) {
    let temp = TempDir::new().expect("temp state");
    let agent_id = seed_agent_and_session(&temp);
    let cleanup = durable_cleanup(&temp);
    let now = SystemTime::now() + Duration::from_secs(60);
    interrupt(cleanup.clone(), now);

    assert!(!temp.path().join("sessions/owner-session").exists());
    assert_eq!(
        std::fs::read_dir(temp.path().join(".sessions.cleanup"))
            .expect("detached session staging")
            .count(),
        1
    );
    assert!(temp.path().join("agents/owned-agent").exists());
    assert!(!tau_core::retired_agent_tombstone(&temp.path().join("agents"), &agent_id).exists());

    super::run_retention_cleanup(cleanup, now);

    assert_eq!(
        std::fs::read_dir(temp.path().join(".sessions.cleanup"))
            .expect("finalized session staging")
            .count(),
        0
    );
    assert!(!temp.path().join("agents/owned-agent").exists());
    assert!(tau_core::retired_agent_tombstone(&temp.path().join("agents"), &agent_id).exists());
}

/// An ephemeral-session startup must resolve earlier durable session detaches
/// before letting their absence make a durable agent eligible for retirement.
#[test]
fn ephemeral_sessions_require_detach_finalization_before_agent_deletion() {
    let temp = TempDir::new().expect("temp state");
    let agent_id = seed_agent_and_session(&temp);
    let mut cleanup = durable_cleanup(&temp);
    let now = SystemTime::now() + Duration::from_secs(60);
    interrupt_session_detach(cleanup.clone(), now);

    let sessions = cleanup.sessions_dir.clone();
    let staging = temp.path().join(".sessions.cleanup");
    let agent = temp.path().join("agents/owned-agent");
    let tombstone = tau_core::retired_agent_tombstone(&temp.path().join("agents"), &agent_id);
    assert!(!sessions.join("owner-session").exists());
    assert_eq!(std::fs::read_dir(&staging).expect("staging").count(), 1);
    assert!(agent.exists());
    assert!(!tombstone.exists());

    cleanup.session_persistence = tau_core::SessionPersistenceMode::Ephemeral;
    cleanup.session_retention = None;
    // Without the source parent, canonical reference scanning can succeed
    // (no sessions), but finalization cannot synchronize the detach boundary.
    std::fs::remove_dir(&sessions).expect("remove empty source parent");
    super::run_retention_cleanup(cleanup.clone(), now);
    assert_eq!(std::fs::read_dir(&staging).expect("staging").count(), 1);
    assert!(agent.exists());
    assert!(!tombstone.exists());

    std::fs::create_dir(&sessions).expect("restore source parent");
    super::run_retention_cleanup(cleanup, now);
    assert_eq!(std::fs::read_dir(&staging).expect("staging").count(), 0);
    assert!(!agent.exists());
    assert!(tombstone.exists());
}
