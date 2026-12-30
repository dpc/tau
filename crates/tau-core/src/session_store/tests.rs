use std::time::Duration;

use tau_proto::{
    CborValue, MessageAgentTarget, MessageDelivered, MessageFactId, MessageParty, PromptOriginator,
    SessionAgentLoaded, ToolCallId, ToolName, ToolRequest, ToolStarted, ToolType,
};

use super::*;

/// The two journals commit independently: only reciprocal generations join,
/// including after reopen. Withdrawal invalidates the unchanged remote side.
#[test]
fn reciprocal_peer_consent_survives_reopen_without_rebinding() {
    use tau_proto::ObservationId;
    use tau_proto::channel_route::RouteMember;
    use tau_proto::peer_consent::{
        PeerConsent, PeerDecision, PeerEndpoint, PeerOffer, SessionPeerConsentChanged,
    };

    let temp = tempfile::tempdir().expect("tempdir");
    let endpoint = |session: &str| PeerEndpoint {
        session: session.parse().expect("session"),
        main: RouteMember {
            agent: AgentId::parse("main").expect("main"),
            creation: ObservationId::random(),
        },
    };
    let a = endpoint("one");
    let b = endpoint("two");
    let offer = |owner: &PeerEndpoint, peer: &PeerEndpoint| PeerOffer {
        owner: owner.clone(),
        peer: peer.clone(),
        generation: ObservationId::random(),
    };
    let left = offer(&a, &b);
    let right = offer(&b, &a);
    let write = |s: &mut SessionStore, local: &PeerOffer, decision| {
        s.append_session_event(
            local.owner.session.as_str(),
            None,
            Event::SessionPeerConsentChanged(Box::new(SessionPeerConsentChanged {
                offer: local.clone(),
                decision,
            })),
        )
    };
    let read = |s: &SessionStore, id: &str| -> Option<PeerConsent> {
        s.session(id)
            .expect("session")
            .peer_consents()
            .first()
            .cloned()
    };
    let active = |s: &SessionStore, id: &str| read(s, id).expect("local offer");
    {
        let mut store = SessionStore::open_fixture(temp.path()).expect("store");
        for e in [&a, &b] {
            let Event::SessionAgentLoaded(mut loaded) = loaded_event(e.session.as_str(), "main")
            else {
                unreachable!()
            };
            loaded.main = true;
            store
                .append_session_event(e.session.as_str(), None, Event::SessionAgentLoaded(loaded))
                .expect("load");
        }
        write(&mut store, &left, PeerDecision::Offer).expect("offer");
        write(&mut store, &right, PeerDecision::Offer).expect("counter offer");
        assert!(!active(&store, "one").matches_remote(&active(&store, "two")));
        write(&mut store, &right, PeerDecision::Accept(left.generation)).expect("accept left");
        assert!(active(&store, "one").matches_remote(&active(&store, "two")));
        write(&mut store, &left, PeerDecision::Accept(right.generation)).expect("accept right");
    }
    let mut store = SessionStore::open_fixture(temp.path()).expect("reopen");
    for e in [&a, &b] {
        store
            .lock_and_load_existing_session(e.session.as_str())
            .expect("reload")
            .expect("session");
    }
    let accepted = active(&store, "two");
    assert!(active(&store, "one").matches_remote(&accepted));
    let mut replaced_main = accepted.clone();
    replaced_main.local.owner.main.creation = ObservationId::random();
    assert!(!active(&store, "one").matches_remote(&replaced_main));
    write(&mut store, &left, PeerDecision::Revoke).expect("withdraw");
    assert!(read(&store, "one").is_none());
    let replaced = offer(&a, &endpoint("two"));
    write(&mut store, &replaced, PeerDecision::Offer).expect("new offer");
    assert!(write(&mut store, &left, PeerDecision::Revoke).is_err());
    assert!(write(&mut store, &left, PeerDecision::Accept(right.generation)).is_err());
    write(
        &mut store,
        &replaced,
        PeerDecision::Accept(right.generation),
    )
    .expect("local decision");
    assert!(!active(&store, "one").matches_remote(&accepted));
}

/// Normal-build inspection state rejects lock/repair mutation without
/// artifacts.
#[test]
fn read_only_session_store_rejects_recovery_without_mutation() {
    let temp = tempfile::tempdir().expect("temporary root");
    let root = temp.path().join("sessions");
    let mut store = SessionStore::read_only(&root);
    let error = store
        .lock_and_load_existing_session("missing-session")
        .expect_err("read-only recovery rejects");
    assert!(error.to_string().contains("unavailable"));
    assert!(!root.exists());
}

/// Resume admission must fail without recreating any path when the selected
/// persisted session disappeared before its writer lock was acquired.
#[test]
fn lock_existing_session_rejects_deleted_target_without_recreation() {
    let temp = tempfile::tempdir().expect("temporary directory");
    {
        let mut store = SessionStore::open_fixture(temp.path()).expect("store opens");
        store
            .record_session_meta("session-1")
            .expect("session metadata is created");
    }
    let session_dir = temp.path().join("session-1");
    std::fs::remove_dir_all(&session_dir).expect("selected session is deleted");

    let mut store = SessionStore::open_fixture(temp.path()).expect("store reopens");
    let error = store
        .lock_and_load_existing_session("session-1")
        .expect_err("deleted session must fail");

    assert!(matches!(
        error,
        SessionStoreError::SessionNotFound { ref session_id }
            if session_id.as_str() == "session-1"
    ));
    assert!(!session_dir.exists());
}

/// Builds one fold-changing durable membership fact.
fn loaded_event(session_id: &str, agent_id: &str) -> Event {
    Event::SessionAgentLoaded(SessionAgentLoaded {
        main: false,
        agent_initialization_id: tau_proto::AgentInitializationId::parse("test-init")
            .expect("test identifier must be valid"),

        session_id: SessionId::parse(session_id).expect("known-safe SessionId must be valid"),
        agent_id: AgentId::parse(agent_id).expect("agent id"),
        ephemeral: false,
    })
}

/// Binding is optional, immutable and reconstructed from a retained membership
/// prefix. An ordinary creation/load orphan does not become main implicitly.
#[test]
fn main_binding_survives_restart_and_rejects_replacement_or_unload() {
    let temp = tempfile::tempdir().expect("tempdir");
    let main = AgentId::parse("main").expect("id");
    let main_load = |id: &str| {
        let Event::SessionAgentLoaded(mut loaded) = loaded_event("session-1", id) else {
            unreachable!()
        };
        loaded.main = true;
        Event::SessionAgentLoaded(loaded)
    };
    {
        let mut store = SessionStore::open_fixture(temp.path()).expect("store");
        store
            .append_session_event("session-1", None, loaded_event("session-1", "orphan"))
            .expect("orphan");
        assert_eq!(
            store.session("session-1").expect("session").main_agent_id(),
            None
        );
        store
            .append_session_event("session-1", None, main_load("main"))
            .expect("bind");
        assert_eq!(
            store.session("session-1").expect("session").main_agent_id(),
            Some(&main)
        );
        assert!(
            store
                .append_session_event("session-1", None, main_load("replacement"))
                .is_err()
        );
        assert!(
            store
                .append_session_event(
                    "session-1",
                    None,
                    Event::SessionAgentUnloaded(tau_proto::SessionAgentUnloaded {
                        session_id: "session-1".parse().expect("id"),
                        agent_id: main.clone()
                    },)
                )
                .is_err()
        );
    }
    let mut store = SessionStore::open_fixture(temp.path()).expect("reopen");
    let membership = store
        .lock_and_load_existing_session("session-1")
        .expect("reload")
        .expect("session");
    assert_eq!(membership.main_agent_id(), Some(&main));
    assert!(membership.contains_agent(&main));
    assert!(
        store
            .append_session_event("session-1", None, main_load("replacement"))
            .is_err()
    );
    store
        .append_session_event("session-1", None, loaded_event("session-1", "worker"))
        .expect("ordinary role reuse is independent");
}

/// Stable configured publisher provenance survives a real framed journal
/// close/reopen cycle.
#[test]
fn extension_provenance_round_trips_through_framed_session_journal() {
    let temp = tempfile::tempdir().expect("tempdir");
    let source = PersistedEventSource::Extension(
        tau_proto::ExtensionName::parse("stable-publisher").expect("extension name"),
    );
    {
        let mut store = SessionStore::open_fixture(temp.path()).expect("store opens");
        store
            .append_session_event_at(
                "session-1",
                Some(source.clone()),
                loaded_event("session-1", "agent-1"),
                UnixMicros::new(41),
            )
            .expect("append session event");
    }

    let reopened = SessionStore::open(temp.path()).expect("store reopens");
    let events = reopened
        .session_events("session-1")
        .expect("read session journal");

    assert_eq!(events.len(), 1);
    assert_eq!(events[0].source, Some(source));
}

fn append_legacy_source_frame(path: &Path, record: PersistedSessionEvent) {
    let mut value = serde_json::to_value(record).expect("serialize record value");
    value["source"] = serde_json::Value::String("legacy-source".to_owned());
    let mut encoded = Vec::new();
    ciborium::into_writer(&value, &mut encoded).expect("encode malformed source record");
    let mut file = OpenOptions::new()
        .append(true)
        .open(path)
        .expect("open journal");
    file.write_all(&(encoded.len() as u64).to_le_bytes())
        .expect("write frame length");
    file.write_all(&encoded).expect("write complete frame");
}

/// A locked restore writer applies the same fail-closed rule to complete old
/// source shapes.
#[test]
fn locked_restore_writer_preserves_complete_invalid_source_frame() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("session-1/restore-events.cbor");
    {
        let mut store = SessionStore::open_fixture(temp.path()).expect("store opens");
        store
            .append_session_restore_event_at(
                "session-1",
                None,
                restore_request("call-1"),
                UnixMicros::new(41),
            )
            .expect("baseline append");
        store
            .release_session("session-1", Duration::from_secs(2))
            .expect("release session before injecting invalid frame");
    }
    append_legacy_source_frame(
        &path,
        PersistedSessionEvent {
            seq: PersistedSessionEventSeq::new(1),
            source: None,
            event: restore_started("call-1"),
            recorded_at: UnixMicros::new(42),
        },
    );
    let before = fs::read(&path).expect("read malformed restore journal");
    let owner = Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("owner"));
    let mut store = SessionStore::open_managed(temp.path(), owner).expect("managed store opens");

    store
        .lock_and_recover_session_restore_events("session-1")
        .expect_err("complete invalid source must fail locked restore recovery");

    assert_eq!(fs::read(&path).expect("read unchanged journal"), before);
}

/// Builds one valid fallback message fact.
fn delivered_message(body: &str) -> Event {
    Event::MessageDelivered(MessageDelivered::new(
        tau_proto::MessagePublisherId::parse("bridge-main")
            .expect("canonical publisher id must satisfy the identifier grammar"),
        MessageAgentTarget::new("missing-agent"),
        MessageFactId::new("message-1"),
        MessageParty {
            stable_id: "sender-1".to_owned(),
            display_name: None,
            sender_auth: None,
            sender_trust: None,
        },
        None,
        body.to_owned(),
    ))
}

/// Builds one valid restore-stream request.
fn restore_request(call_id: &str) -> Event {
    Event::ToolRequest(ToolRequest {
        call_id: ToolCallId::from(call_id),
        tool_name: ToolName::new("demo"),
        tool_type: ToolType::Function,
        arguments: CborValue::Null,
        agent_id: AgentId::parse("agent-1").expect("agent id"),
        originator: PromptOriginator::User,
    })
}

/// Ordinary and restore appends fit an admission pool smaller than even one
/// charged copy of the visible or hidden predecessor payloads. The retained
/// body stays in place, and cold replay keeps both sequence domains intact.
#[test]
fn long_session_history_keeps_incremental_normal_and_restore_admission() {
    let temp = tempfile::tempdir().expect("tempdir");
    {
        let mut store = SessionStore::open_fixture(temp.path()).expect("seed store");
        for seq in 0..12 {
            store
                .append_session_event_at(
                    "session-1",
                    None,
                    delivered_message(&"x".repeat(1024 * 1024)),
                    UnixMicros::new(seq),
                )
                .expect("seed history");
        }
    }
    for mode in [SessionPreparationMode::Resume, SessionPreparationMode::New] {
        let owner = Arc::new(
            SemanticPersistenceOwner::new(crate::PersistenceCapacity {
                max_frames: 16,
                max_streams: 4,
                max_bytes: 4 * 1024 * 1024,
            })
            .expect("bounded owner"),
        );
        let mut store = SessionStore::open_managed(temp.path(), owner).expect("managed");
        store.prepare_session("session-1", mode).expect("prepare");
        let sid = SessionId::parse("session-1").expect("session");
        let first_payload = |store: &SessionStore| {
            let projection = &store.managed[&sid];
            let first = if mode == SessionPreparationMode::New {
                &projection.hidden_predecessor_events[0]
            } else {
                projection.events.iter().next().expect("seed history")
            };
            match &first.event {
                Event::MessageDelivered(message) => message.text.as_ptr(),
                _ => unreachable!("seeded message"),
            }
        };
        let before = first_payload(&store);
        let next = store.managed[&sid].membership.next_event_seq();
        store
            .append_session_event_at(
                "session-1",
                None,
                loaded_event("session-1", "new-agent"),
                UnixMicros::new(20),
            )
            .expect("normal append");
        store
            .append_session_restore_event_at(
                "session-1",
                None,
                restore_request("restored-call"),
                UnixMicros::new(21),
            )
            .expect("restore append");
        assert_eq!(first_payload(&store), before, "retained body was copied");
        assert_eq!(store.managed[&sid].membership.next_event_seq(), next.next());
        store
            .release_session("session-1", Duration::from_secs(2))
            .expect("release");
    }
    let cold = SessionStore::open(temp.path()).expect("cold");
    assert_eq!(
        cold.session_events("session-1")
            .expect("normal replay")
            .len(),
        14
    );
    assert_eq!(
        cold.session_restore_events("session-1")
            .expect("restore replay")
            .len(),
        2
    );
}

/// Growing either inline record vector past 1024 events used to exceed this
/// entire pool even when the worker was idle. Cross that boundary, resume
/// with no spare capacity, then compare both live windows with cold replay.
#[test]
fn session_growth_and_resume_fit_a_small_admission_pool() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let session = "session-1";
    let mut live = None;
    for (mode, range) in [
        (SessionPreparationMode::New, 0..1024),
        (SessionPreparationMode::Resume, 1024..1090),
    ] {
        let owner = Arc::new(
            SemanticPersistenceOwner::new(crate::PersistenceCapacity {
                max_frames: 512,
                max_streams: 4,
                max_bytes: 2 * 1024 * 1024,
            })
            .expect("bounded owner"),
        );
        let mut store =
            SessionStore::open_managed(tmp.path(), owner.clone()).expect("managed store");
        store.prepare_session(session, mode).expect("prepare");
        if let Some((ordinary, restore)) = live.take() {
            assert_eq!(store.session_events(session).expect("ordinary"), ordinary);
            assert_eq!(
                store.session_restore_events(session).expect("restore"),
                restore
            );
        }
        // Test projection growth, not whether the worker can keep pace.
        // Keep a bounded batch outstanding even on the slowest writer.
        for batch in range.clone().step_by(128) {
            owner.pause_frame_writes_for_test(true);
            for seq in batch..(batch + 128).min(range.end) {
                let at = UnixMicros::new(seq);
                store
                    .append_session_event_at(session, None, delivered_message("small"), at)
                    .expect("normal append");
                store
                    .append_session_restore_event_at(
                        session,
                        None,
                        restore_request(&seq.to_string()),
                        at,
                    )
                    .expect("restore append");
            }
            owner.pause_frame_writes_for_test(false);
            owner.wait_for_fixture_durability().expect("drain batch");
        }
        live = Some((
            store.session_events(session).expect("ordinary"),
            store.session_restore_events(session).expect("restore"),
        ));
        store
            .release_session(session, Duration::from_secs(5))
            .expect("release");
    }
    let cold = SessionStore::open(tmp.path()).expect("cold");
    let (ordinary, restore) = live.expect("live windows");
    assert_eq!(ordinary.len(), 1090);
    assert_eq!(restore.len(), 1090);
    assert_eq!(
        cold.session_events(session).expect("cold ordinary"),
        ordinary
    );
    assert_eq!(
        cold.session_restore_events(session).expect("cold restore"),
        restore
    );
}

/// Builds one valid restore-stream start.
fn restore_started(call_id: &str) -> Event {
    Event::ToolStarted(ToolStarted {
        model_visible_name: None,
        parent_call_id: None,
        invocation_policy: tau_proto::ToolInvocationPolicy::default(),
        call_id: ToolCallId::from(call_id),
        tool_name: ToolName::new("demo"),
        arguments: CborValue::Null,
        agent_id: AgentId::parse("agent-1").expect("agent id"),
        originator: PromptOriginator::User,
    })
}

/// Strict session replay rejects a partial frame even when a complete valid
/// frame follows it.
#[test]
fn strict_replay_rejects_partial_frame_before_valid_suffix() {
    let temp = tempfile::tempdir().expect("tempdir");
    let journal_path;
    {
        let mut store = SessionStore::open_fixture(temp.path()).expect("store opens");
        store
            .append_session_event_at(
                "session-1",
                None,
                delivered_message("baseline"),
                UnixMicros::new(41),
            )
            .expect("baseline appends");
        journal_path = temp.path().join("session-1/events.cbor");
    }
    let record = PersistedSessionEvent {
        seq: PersistedSessionEventSeq::new(1),
        source: None,
        event: delivered_message("suffix"),
        recorded_at: UnixMicros::new(42),
    };
    append_partial_frame_and_valid_suffix(&journal_path, &record);

    let error = SessionStore::open(temp.path()).expect_err("strict replay rejects torn frame");

    assert!(matches!(
        error,
        SessionStoreError::Read { path, source }
            if path == journal_path && source.kind() == io::ErrorKind::UnexpectedEof
    ));
}

/// A deterministic failure after writing the replacement temporary file leaves
/// the preceding valid manifest byte-for-byte intact.
#[test]
fn failed_manifest_replacement_preserves_previous_manifest() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("meta.json");
    let original = SessionMeta {
        created_at: 11,
        last_touched: 12,
    };
    write_meta(&path, &original).expect("write baseline manifest");
    let before = fs::read(&path).expect("read baseline manifest");
    let replacement = SessionMeta {
        created_at: 11,
        last_touched: 13,
    };

    let error = write_meta_with(&path, &replacement, |_| {
        Err(io::Error::other("injected pre-replacement failure"))
    })
    .expect_err("injected replacement failure");

    assert!(matches!(error, SessionStoreError::Write { .. }));
    assert_eq!(fs::read(&path).expect("read preserved manifest"), before);
    assert_eq!(
        fs::read_dir(temp.path())
            .expect("list manifest directory")
            .count(),
        1,
        "failed replacement must remove its temporary file"
    );
}

/// Refreshing malformed canonical state fails closed and never silently assigns
/// a new creation timestamp.
#[test]
fn malformed_manifest_refresh_preserves_invalid_bytes() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut store = SessionStore::open_fixture(temp.path()).expect("store opens");
    let path = temp.path().join("session-1/meta.json");
    fs::create_dir_all(path.parent().expect("manifest parent")).expect("create session");
    fs::write(&path, b"{not-json").expect("write malformed manifest");

    let error = store
        .record_session_meta("session-1")
        .expect_err("malformed canonical manifest must fail");

    assert!(matches!(
        error,
        SessionStoreError::Read { .. } | SessionStoreError::Persistence(_)
    ));
    assert_eq!(
        fs::read(path).expect("read malformed manifest"),
        b"{not-json"
    );
}

/// A missing manifest does not establish durable-session existence even when
/// other session artifacts remain in the directory.
#[test]
fn missing_manifest_is_not_listed_or_resumable() {
    let temp = tempfile::tempdir().expect("tempdir");
    let session_dir = temp.path().join("session-1");
    let manifest = session_dir.join("meta.json");
    {
        let mut store = SessionStore::open_fixture(temp.path()).expect("seed store");
        store
            .append_session_event_at(
                "session-1",
                None,
                delivered_message("baseline"),
                UnixMicros::new(41),
            )
            .expect("seed session");
        store
            .release_session("session-1", Duration::from_secs(2))
            .expect("release session");
    }
    assert!(session_dir.join("lock").is_file(), "session lock remains");
    fs::remove_file(&manifest).expect("remove only the manifest");

    assert!(
        list_session_metas(temp.path())
            .expect("list session manifests")
            .is_empty()
    );
    assert!(!manifest.exists(), "listing must not recreate manifest");
    let owner = Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("owner"));
    let mut store = SessionStore::open_managed(temp.path(), owner).expect("managed store opens");
    assert!(matches!(
        store
            .lock_and_load_existing_session("session-1")
            .expect_err("orphan session must not resume"),
        SessionStoreError::SessionNotFound { .. }
    ));
    assert!(!manifest.exists(), "resume must not recreate manifest");
}

/// Inspection validates both artifacts and caches only committed membership.
#[test]
fn inspection_requires_journal_and_valid_manifest() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let dir = temp.path().join("session-1");
    fs::create_dir(&dir)?;
    let journal = dir.join("events.cbor");
    let manifest = dir.join("meta.json");
    fs::write(&journal, [])?;
    let mut store = SessionStore::open(temp.path())?;
    assert!(store.load_session("session-1")?.is_none());

    fs::write(&manifest, b"{}")?;
    assert!(matches!(
        store.load_session("session-1"),
        Err(SessionStoreError::Read { path, source })
            if path == manifest && source.kind() == io::ErrorKind::InvalidData
    ));
    fs::remove_file(&journal)?;
    write_meta(
        &manifest,
        &SessionMeta {
            created_at: 11,
            last_touched: 12,
        },
    )?;
    assert!(store.load_session("session-1")?.is_none());
    fs::write(&journal, [])?;
    assert!(store.load_session("session-1")?.is_some());
    Ok(())
}

/// Optional reads tolerate missing journals, not failed path traversal.
#[test]
fn optional_journal_reads_propagate_open_errors() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let mut store = SessionStore::open_lazy(temp.path())?;
    let id = "session-1";
    assert!(store.load_session(id)?.is_none());
    assert!(store.session_events(id)?.is_empty());
    assert!(store.durable_session_history(id)?.is_empty());
    assert!(store.session_restore_events(id)?.is_empty());

    let dir = temp.path().join(id);
    fs::write(&dir, [])?;
    for (error, name) in [
        (
            store
                .load_session(id)
                .expect_err("session path is not a directory"),
            "events.cbor",
        ),
        (
            store
                .session_events(id)
                .expect_err("session path is not a directory"),
            "events.cbor",
        ),
        (
            store
                .durable_session_history(id)
                .expect_err("session path is not a directory"),
            "events.cbor",
        ),
        (
            store
                .session_restore_events(id)
                .expect_err("session path is not a directory"),
            "restore-events.cbor",
        ),
    ] {
        assert!(matches!(
            error,
            SessionStoreError::Open { path, source }
                if path == dir.join(name) && source.kind() == io::ErrorKind::NotADirectory
        ));
    }
    Ok(())
}

/// Strict restore replay rejects a partial frame before a valid suffix.
#[test]
fn strict_restore_replay_rejects_partial_frame_before_valid_suffix() {
    let temp = tempfile::tempdir().expect("tempdir");
    let restore_path;
    {
        let mut store = SessionStore::open_fixture(temp.path()).expect("store opens");
        store
            .append_session_restore_event_at(
                "session-1",
                None,
                restore_request("call-1"),
                UnixMicros::new(41),
            )
            .expect("baseline restore appends");
        restore_path = temp.path().join("session-1/restore-events.cbor");
    }
    let record = PersistedSessionEvent {
        seq: PersistedSessionEventSeq::new(1),
        source: None,
        event: restore_started("call-1"),
        recorded_at: UnixMicros::new(42),
    };
    append_partial_frame_and_valid_suffix(&restore_path, &record);
    let store = SessionStore::open(temp.path()).expect("ordinary store opens");

    let error = store
        .session_restore_events("session-1")
        .expect_err("strict restore replay rejects torn frame");

    assert!(matches!(
        error,
        SessionStoreError::Read { path, source }
            if path == restore_path && source.kind() == io::ErrorKind::UnexpectedEof
    ));
}

/// Appends a length header whose incomplete payload looks like a valid frame.
fn append_partial_frame_and_valid_suffix(path: &Path, record: &PersistedSessionEvent) {
    let mut encoded = Vec::new();
    ciborium::into_writer(record, &mut encoded).expect("encode suffix");
    let mut journal = OpenOptions::new()
        .append(true)
        .open(path)
        .expect("open journal");
    let len = encoded.len() as u64;
    journal
        .write_all(&(8 + len + 1).to_le_bytes())
        .expect("declare a payload one byte longer than the framed suffix");
    journal
        .write_all(&len.to_le_bytes())
        .expect("write valid suffix header");
    journal.write_all(&encoded).expect("write valid suffix");
}

const SESSION: &str = "window";

fn load(id: &str, main: bool, ephemeral: bool) -> Event {
    let Event::SessionAgentLoaded(mut loaded) = loaded_event(SESSION, id) else {
        unreachable!()
    };
    loaded.main = main;
    loaded.ephemeral = ephemeral;
    Event::SessionAgentLoaded(loaded)
}

fn unload(id: &str) -> Event {
    Event::SessionAgentUnloaded(tau_proto::SessionAgentUnloaded {
        session_id: SESSION.parse().expect("identifier"),
        agent_id: AgentId::parse(id).expect("identifier"),
    })
}

fn overlay(store: &mut SessionStore, event: Event) -> Result<u64, SessionStoreError> {
    store
        .append_session_event_at_with_persistence(
            SESSION,
            None,
            event,
            UnixMicros::now(),
            SessionPersistenceMode::Ephemeral,
        )
        .map(|outcome| outcome.seq.get())
}

fn managed(root: &Path) -> SessionStore {
    SessionStore::open_managed(
        root,
        Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("owner")),
    )
    .expect("store")
}

/// New hides valid predecessors from the runtime, not from append validation.
#[test]
fn new_window_preserves_hidden_main_and_consent_across_resume() -> Result<(), Box<dyn Error>> {
    use tau_proto::ObservationId;
    use tau_proto::channel_route::RouteMember;
    use tau_proto::peer_consent::{
        PeerDecision, PeerEndpoint, PeerOffer, SessionPeerConsentChanged,
    };
    let endpoint = |session: &str| PeerEndpoint {
        session: session.parse().expect("session id"),
        main: RouteMember {
            agent: AgentId::parse("main").expect("main id"),
            creation: ObservationId::random(),
        },
    };
    let offer = Event::SessionPeerConsentChanged(Box::new(SessionPeerConsentChanged {
        offer: PeerOffer {
            owner: endpoint(SESSION),
            peer: endpoint("remote"),
            generation: ObservationId::random(),
        },
        decision: PeerDecision::Offer,
    }));
    let temp = tempfile::tempdir()?;
    let mut store = managed(temp.path());
    store.prepare_session(SESSION, SessionPreparationMode::New)?;
    for event in [
        load("main", true, false),
        load("hidden", false, false),
        offer.clone(),
    ] {
        store.append_session_event(SESSION, None, event)?;
    }
    store.release_session(SESSION, Duration::from_secs(2))?;
    store.prepare_session(SESSION, SessionPreparationMode::New)?;
    assert!(
        store
            .session(SESSION)
            .expect("prepared")
            .loaded_agents()
            .is_empty()
    );
    for event in [load("other", true, false), unload("main")] {
        assert!(matches!(
            store.append_session_event(SESSION, None, event),
            Err(SessionStoreError::InvalidEvent { .. })
        ));
    }
    assert!(overlay(&mut store, load("hidden", false, true)).is_err());
    assert_eq!(
        store
            .append_session_event(SESSION, None, load("visible", false, false))?
            .seq
            .get(),
        3
    );
    store.append_session_event(SESSION, None, load("main", true, false))?;
    assert!(matches!(
        store.append_session_event(SESSION, None, offer),
        Err(SessionStoreError::InvalidEvent { .. })
    ));
    let suffix = store.session_events(SESSION)?;
    assert_eq!(suffix.len(), 2);
    assert_eq!(
        store.session(SESSION).expect("prepared"),
        &SessionMembership::from_events(SESSION.parse()?, &suffix)
    );
    let history = store.durable_session_history(SESSION)?;
    assert_eq!(history.len(), 5);
    store.release_session(SESSION, Duration::from_secs(2))?;
    store.prepare_session(SESSION, SessionPreparationMode::Resume)?;
    assert_eq!(
        store.session(SESSION).expect("prepared"),
        &SessionMembership::from_events(SESSION.parse()?, &history)
    );
    Ok(())
}

/// Live and late subscribers see the same members; restart sees durable only.
#[test]
fn managed_membership_overlay_interleaves_without_aliasing_or_cursor_drift()
-> Result<(), Box<dyn Error>> {
    let temp = tempfile::tempdir()?;
    let mut store = managed(temp.path());
    store.prepare_session(SESSION, SessionPreparationMode::New)?;
    store.append_session_event(SESSION, None, load("a", false, false))?;
    assert!(overlay(&mut store, load("a", false, true)).is_err());
    assert!(overlay(&mut store, unload("a")).is_err());
    assert_eq!(overlay(&mut store, load("e", false, true))?, 0);
    assert!(
        store
            .append_session_event(SESSION, None, unload("e"))
            .is_err()
    );
    assert_eq!(
        store
            .append_session_event(SESSION, None, load("b", false, false))?
            .seq
            .get(),
        1
    );
    assert_eq!(overlay(&mut store, unload("e"))?, 1);
    assert!(
        !store
            .session(SESSION)
            .expect("prepared")
            .contains_agent(&AgentId::parse("e")?)
    );
    assert!(
        store
            .append_session_event(SESSION, None, load("e", true, false))
            .is_err()
    );
    assert_eq!(overlay(&mut store, load("e", false, true))?, 2);
    let durable = SessionMembership::from_events(SESSION.parse()?, &store.session_events(SESSION)?);
    let mut live = durable.clone();
    live.apply_ephemeral_membership_overlay(&store.ephemeral_membership_events(SESSION)?)?;
    assert_eq!(store.session(SESSION), Some(&live));
    assert_eq!(store.load_session(SESSION)?, Some(&live));
    assert_eq!(store.lock_and_load_session(SESSION)?, Some(&live));
    assert_eq!(store.lock_and_load_existing_session(SESSION)?, Some(&live));
    assert_eq!(store.sessions(), [&live]);
    store.release_session(SESSION, Duration::from_secs(2))?;
    assert!(store.session(SESSION).is_none());
    assert!(store.ephemeral_membership_events(SESSION)?.is_empty());
    store.prepare_session(SESSION, SessionPreparationMode::Resume)?;
    assert_eq!(store.session(SESSION), Some(&durable));
    store.append_session_event(SESSION, None, load("e", true, false))?;
    Ok(())
}

/// An overlay can predate preparation; a conflict discovered under the
/// lock must leave both streams free, and the original overlay intact.
#[test]
fn overlay_first_conflict_releases_both_streams() -> Result<(), Box<dyn Error>> {
    let temp = tempfile::tempdir()?;
    let mut store = managed(temp.path());
    overlay(&mut store, load("e", false, true))?;
    overlay(&mut store, unload("e"))?;
    assert!(!temp.path().join(SESSION).exists());
    let mut other = managed(temp.path());
    other.prepare_session(SESSION, SessionPreparationMode::Create)?;
    other.append_session_event(SESSION, None, load("e", false, false))?;
    other.release_session(SESSION, Duration::from_secs(2))?;
    store
        .prepare_session(SESSION, SessionPreparationMode::New)
        .expect_err("overlay conflict");
    assert!(store.managed_persistence_leases(SESSION).is_empty());
    assert_eq!(store.ephemeral_membership_events(SESSION)?.len(), 2);
    other.prepare_session(SESSION, SessionPreparationMode::Resume)?;
    other.append_session_event(SESSION, None, unload("e"))?;
    other.release_session(SESSION, Duration::from_secs(2))?;
    store.prepare_session(SESSION, SessionPreparationMode::Resume)?;
    overlay(&mut store, load("e", false, true))?;
    let before = store.session(SESSION).cloned();
    store
        .release_session(SESSION, Duration::ZERO)
        .expect_err("expired deadline");
    assert_eq!(store.session(SESSION), before.as_ref());
    assert_eq!(store.ephemeral_membership_events(SESSION)?.len(), 3);
    Ok(())
}

/// An overlay added before preparation must compose with the existing
/// durable snapshot rather than masking its members or aliasing its main.
#[test]
fn overlay_first_respects_existing_durable_snapshot() -> Result<(), Box<dyn Error>> {
    let temp = tempfile::tempdir()?;
    let mut writer = managed(temp.path());
    writer.prepare_session(SESSION, SessionPreparationMode::Create)?;
    writer.append_session_event(SESSION, None, load("main", true, false))?;
    writer.release_session(SESSION, Duration::from_secs(2))?;

    let mut store = managed(temp.path());
    assert_eq!(overlay(&mut store, load("e", false, true))?, 0);
    assert!(overlay(&mut store, load("main", false, true)).is_err());
    assert!(overlay(&mut store, unload("main")).is_err());
    let mut expected =
        SessionMembership::from_events(SESSION.parse()?, &store.session_events(SESSION)?);
    expected.apply_ephemeral_membership_overlay(&store.ephemeral_membership_events(SESSION)?)?;
    assert_eq!(store.load_session(SESSION)?, Some(&expected));
    store.prepare_session(SESSION, SessionPreparationMode::Resume)?;
    assert_eq!(store.sessions(), [&expected]);
    Ok(())
}
