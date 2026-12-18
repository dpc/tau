//! Managed replay must validate complete frames before modifying any torn tail.

use std::fs;

use tau_proto::{SessionId, UnixMicros};

use super::startup_reset::{SESSION, policy, seed};
use super::*;
use crate::{PersistedAgentEvent, PersistedSessionEvent, PersistedSessionEventSeq};

const AGENT: &str = "managed-agent";

/// Put extra bytes inside the declared length, distinct from a torn next
/// header.
fn frame(record: &impl serde::Serialize, extra: &[u8]) -> Vec<u8> {
    let mut payload = Vec::new();
    ciborium::into_writer(record, &mut payload).expect("encode record");
    payload.extend_from_slice(extra);
    let mut bytes = (payload.len() as u64).to_le_bytes().to_vec();
    bytes.extend(payload);
    bytes
}

fn session_record(seq: u64) -> PersistedSessionEvent {
    PersistedSessionEvent {
        seq: PersistedSessionEventSeq::new(seq),
        source: None,
        event: loaded_event(SESSION),
        recorded_at: UnixMicros::new(8),
    }
}

/// Reject nonzero origins, gaps, duplicates and junk even when New hides
/// predecessors. A same-daemon replay of its valid suffix must still fold.
#[test]
fn complete_session_sequence_and_runtime_window_have_distinct_origins() {
    let root = tempfile::tempdir().expect("root");
    seed(root.path(), false);
    let sessions = root.path().join("sessions");
    let journal = sessions.join(SESSION).join("events.cbor");
    let owner = Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("owner"));
    let mut store = SessionStore::open_managed(&sessions, owner.clone()).expect("sessions");
    let valid = frame(&session_record(0), &[]);
    for bytes in [
        frame(&session_record(1), &[]),
        [valid.clone(), frame(&session_record(2), &[])].concat(),
        valid.repeat(2),
        [valid.repeat(2), vec![1, 2, 3]].concat(),
        frame(&session_record(0), &[0]),
    ] {
        fs::write(&journal, &bytes).expect("invalid sequence or frame");
        for mode in [
            SessionPreparationMode::Resume,
            SessionPreparationMode::CreateOrResume,
            SessionPreparationMode::New,
        ] {
            store
                .prepare_session(SESSION, mode)
                .expect_err("reject invalid history");
            assert!(store.managed_persistence_leases(SESSION).is_empty());
            assert_eq!(fs::read(&journal).expect("unchanged journal"), bytes);
        }
    }
    fs::write(&journal, valid).expect("valid prefix");
    store
        .prepare_session(SESSION, SessionPreparationMode::New)
        .expect("new window");
    for time in [9, 10] {
        store
            .append_session_event_at(SESSION, None, loaded_event(SESSION), UnixMicros::new(time))
            .expect("append");
    }
    let events = store.session_events(SESSION).expect("runtime suffix");
    assert_eq!(
        events
            .iter()
            .map(|event| event.seq.get())
            .collect::<Vec<_>>(),
        [1, 2]
    );
    let membership =
        crate::SessionMembership::from_events(SessionId::parse(SESSION).expect("id"), &events);
    assert_eq!(membership.loaded_agents().len(), 1);
    owner
        .release(
            &store.managed_persistence_leases(SESSION),
            Duration::from_secs(2),
        )
        .expect("release");
    store.finish_managed_release(SESSION);
    store
        .prepare_session(SESSION, SessionPreparationMode::Resume)
        .expect("cold replay");
    assert_eq!(
        store.session_events(SESSION).expect("full history").len(),
        3
    );
}

/// Both journals and startup preflight must pass before either repair.
#[test]
fn session_repair_waits_for_restore_validation_and_agent_preflight() {
    let root = tempfile::tempdir().expect("root");
    seed(root.path(), true);
    let sessions = root.path().join("sessions");
    let journal = sessions.join(SESSION).join("events.cbor");
    let restore = sessions.join(SESSION).join("restore-events.cbor");
    let valid = fs::read(&journal).expect("prefix");
    let torn = [valid.clone(), vec![1, 2, 3]].concat();
    fs::write(&journal, &torn).expect("torn ordinary");
    let owner = Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("owner"));
    let mut store = SessionStore::open_managed(&sessions, owner.clone()).expect("sessions");
    let mut started = session_record(0);
    started.event = tau_proto::Event::ToolStarted(tau_proto::ToolStarted {
        model_visible_name: None,
        parent_call_id: None,
        invocation_policy: Default::default(),
        call_id: tau_proto::ToolCallId::from("call-1"),
        tool_name: tau_proto::ToolName::new("demo"),
        arguments: tau_proto::CborValue::Null,
        agent_id: tau_proto::AgentId::parse(AGENT).expect("id"),
        originator: tau_proto::PromptOriginator::User,
    });
    let tail = [10u64.to_le_bytes().as_slice(), &[1, 2]].concat();
    for bytes in [
        frame(&started, &[0]),
        [valid.clone(), tail.clone()].concat(),
    ] {
        fs::write(&restore, &bytes).expect("invalid restore");
        store
            .prepare_session(SESSION, SessionPreparationMode::Resume)
            .expect_err("invalid restore");
        assert!(store.managed_persistence_leases(SESSION).is_empty());
        assert_eq!(fs::read(&journal).expect("ordinary"), torn);
        assert_eq!(fs::read(&restore).expect("restore"), bytes);
    }
    let restore_prefix = frame(&started, &[]);
    let torn_restore = [restore_prefix.clone(), tail].concat();
    fs::write(&restore, &torn_restore).expect("torn restore");
    let agent_path = root.path().join("agents").join(AGENT).join("events.cbor");
    let mut record: PersistedAgentEvent =
        tau_proto::decode_message_from_slice(&fs::read(&agent_path).expect("agent")[8..])
            .expect("record");
    record.trace_origin = Some(crate::AgentTraceOrigin {
        session_id: SessionId::parse(SESSION).expect("id"),
        project_root: b"/project".to_vec(),
    });
    owner.bind_agent_load_policy(|_| true);
    fs::write(&agent_path, frame(&record, &[0])).expect("junk inside frame");
    store
        .prepare_session_for_startup(
            SESSION,
            SessionPreparationMode::Resume,
            policy(root.path(), false),
        )
        .expect_err("preflight rejects junk");
    assert_eq!(fs::read(&journal).expect("ordinary"), torn);
    assert_eq!(fs::read(&restore).expect("restore"), torn_restore);
    fs::write(&agent_path, frame(&record, &[])).expect("fix agent");
    store
        .prepare_session_for_startup(
            SESSION,
            SessionPreparationMode::Resume,
            policy(root.path(), false),
        )
        .expect("repair");
    assert_eq!(fs::read(&journal).expect("ordinary"), valid);
    assert_eq!(fs::read(&restore).expect("restore"), restore_prefix);
}

/// A rejected prefix preserves the checkpoint as well as the torn suffix.
#[test]
fn agent_repair_waits_for_complete_frame_validation() {
    let root = tempfile::tempdir().expect("root");
    seed(root.path(), true);
    let agents = root.path().join("agents");
    let journal = agents.join(AGENT).join("events.cbor");
    let checkpoint = agents.join(AGENT).join("meta.json");
    let meta = fs::read(&checkpoint).expect("checkpoint");
    let valid = fs::read(&journal).expect("prefix");
    let mut record: PersistedAgentEvent =
        tau_proto::decode_message_from_slice(&valid[8..]).expect("record");
    let junk = frame(&record, &[0]);
    record.seq = crate::PersistedAgentEventSeq::new(1);
    let owner = Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("owner"));
    let mut store = AgentStore::open_managed(&agents, owner).expect("agents");
    for bytes in [junk, [frame(&record, &[]), vec![1, 2, 3]].concat()] {
        fs::write(&journal, &bytes).expect("corrupt agent");
        store
            .prepare_existing_agent(AGENT)
            .expect_err("invalid prefix");
        assert!(store.managed_persistence_leases().is_empty());
        assert_eq!(fs::read(&journal).expect("unchanged journal"), bytes);
        assert_eq!(fs::read(&checkpoint).expect("checkpoint"), meta);
    }
    fs::write(&journal, [valid.clone(), vec![1, 2, 3]].concat()).expect("valid torn");
    store.prepare_existing_agent(AGENT).expect("repair");
    assert_eq!(fs::read(&journal).expect("repaired"), valid);
    assert!(!checkpoint.try_exists().expect("checkpoint invalidated"));
}

/// Recovery cannot shorten the journal until checkpoint removal is durable.
#[test]
fn agent_repair_waits_for_checkpoint_directory_sync() {
    let root = tempfile::tempdir().expect("root");
    seed(root.path(), true);
    let agents = root.path().join("agents");
    let journal = agents.join(AGENT).join("events.cbor");
    let mut torn = fs::read(&journal).expect("prefix");
    torn.extend([1, 2, 3]);
    fs::write(&journal, &torn).expect("torn tail");
    let backend = Arc::new(WriteFaultBackend::new());
    let owner = Arc::new(
        SemanticPersistenceOwner::with_test_backend(Default::default(), backend.clone())
            .expect("owner"),
    );
    let mut store = AgentStore::open_managed(&agents, owner).expect("agents");
    backend.fail_next_sync_all.store(true, Ordering::SeqCst);
    store
        .prepare_existing_agent(AGENT)
        .expect_err("failed invalidation sync");
    assert_eq!(fs::read(&journal).expect("unchanged journal"), torn);
    assert!(
        !agents
            .join(AGENT)
            .join("meta.json")
            .try_exists()
            .expect("removed")
    );
    store
        .prepare_existing_agent(AGENT)
        .expect("retry with absent checkpoint");
}
