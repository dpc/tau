use std::os::unix::fs::symlink;
use std::sync::Arc;

use tau_proto::{
    AgentInitializationId, AgentPromptSubmitted, AgentStarted, AudioReference,
    InternalPromptContent, SessionAgentLoaded, SessionAgentUnloaded,
};

use super::*;
#[cfg(target_os = "linux")]
use crate::blob_store::{put_fixture, write_json};

fn fixture(source: &Path, audio: BlobDescriptor) -> Result<SessionId> {
    let session = SessionId::parse("selected")?;
    let mut sessions = SessionStore::open_fixture(source.join("sessions"))?;
    let mut agents = AgentStore::open_fixture(source.join("agents"))?;
    for name in ["loaded", "unloaded", "unrelated"] {
        let agent = AgentId::parse(name)?;
        agents.append_agent_event(
            name,
            None,
            Event::AgentStarted(AgentStarted {
                creator: Some(tau_proto::AgentCreator::default()),
                agent_id: agent.clone(),
                parent_agent: None,
                role: "test".to_owned(),
                display_name: None,
                metadata: Vec::new(),
                ephemeral: false,
            }),
        )?;
        if name == "unrelated" {
            continue;
        }
        sessions.append_session_event(
            &session,
            None,
            Event::SessionAgentLoaded(SessionAgentLoaded {
                main: false,
                agent_initialization_id: AgentInitializationId::parse(name)?,
                session_id: session.clone(),
                agent_id: agent.clone(),
                ephemeral: false,
            }),
        )?;
        if name == "unloaded" {
            sessions.append_session_event(
                &session,
                None,
                Event::SessionAgentUnloaded(SessionAgentUnloaded {
                    session_id: session.clone(),
                    agent_id: agent.clone(),
                }),
            )?;
            agents.append_agent_event(
                name,
                None,
                Event::AgentPromptSubmitted(AgentPromptSubmitted {
                    internal_content: Some(InternalPromptContent::DataWithAudio(
                        tau_proto::ContextMessage::builder("transcript"),
                        Box::new(AudioReference {
                            blob: audio.clone(),
                        }),
                    )),
                    delayed: false,
                    agent_id: agent,
                    text: "transcript".to_owned(),
                    trusted_internal_spans: Vec::new(),
                    message_class: tau_proto::PromptMessageClass::Internal,
                    internal_kind: None,
                    originator: tau_proto::PromptOriginator::User,
                    submission_source: tau_proto::PromptSubmissionSource::HarnessInternal,
                    display_name: None,
                    ctx_id: None,
                    inference_activation: false,
                }),
            )?;
        }
    }
    sessions.record_session_meta(&session)?;
    fs::create_dir_all(source.join("sessions/selected/ext/test"))?;
    fs::write(source.join("sessions/selected/ext/test/data"), b"state")?;
    fs::create_dir_all(source.join("sessions/unrelated"))?;
    fs::create_dir_all(source.join("ext/std-pim"))?;
    Ok(session)
}

#[test]
#[cfg(target_os = "linux")]
fn staged_session_replays_unloaded_audio_and_preserves_only_selected_roots() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let source = temp.path().join("original");
    let destination = temp.path().join("copy");
    let mut blobs = BlobStore::new(&source);
    fs::create_dir(&source)?;
    let (_, audio) = put_fixture(&mut blobs, "fixture", "one", b"audio", 1);
    let (_, extra) = put_fixture(&mut blobs, "fixture", "one", b"extra", 1);
    let (_, unrelated) = put_fixture(&mut blobs, "fixture", "one", b"unrelated", 1);
    let session = fixture(&source, audio.clone())?;
    let clock = "sessions/selected/timer-clean-stop";
    fs::write(source.join(clock), 42u64.to_le_bytes())?;
    let agent = AgentId::parse("loaded")?;
    let legacy = BlobDescriptor::from_bytes(b"legacy", tau_proto::BlobIdentity::LegacyPayload)?;
    blobs.ingest(&legacy, b"legacy", || true)?;
    blobs.retain_transcript_blob(&agent, &legacy)?;
    blobs.retain_transcript_blob(&AgentId::parse("unrelated")?, &unrelated)?;
    let digest = blobs.storage_digest(&legacy.key)?;
    fs::remove_dir_all(blobs.object_directory(&digest)?)?;
    // Offline sources can predate the CBOR store. Neither dry-run nor copy
    // may convert a protected-only source or its ownership manifest.
    let protected = blobs.object_directory(&digest)?;
    let owner = blobs.transcript_owner_dir(&agent);
    fs::remove_file(protected.join("meta.cbor"))?;
    fs::remove_file(owner.join("roots.cbor"))?;
    write_json(
        &protected.join("meta.json"),
        &serde_json::json!({
            "version": 1, "size": legacy.size, "last_put_at": 1,
        }),
    )?;
    write_json(
        &owner.join("roots.json"),
        &serde_json::json!({
            "version": 1, "agent_id": agent, "artifacts": {(legacy.key.as_str()): legacy.size},
        }),
    )?;
    fs::remove_file(blobs.root.join(".lock"))?;
    let keys = &[extra.key];
    let report = stage_session(&source, &session, None, keys)?;
    assert_eq!(report.agents.len(), 2);
    assert_eq!(report.blobs, 3);
    assert!(report.missing_blobs.is_empty());
    assert_eq!(
        stage_session(&source, &session, Some(&destination), keys)?,
        report
    );
    assert!(stage_session(&source, &session, Some(&destination), keys).is_err());
    assert!(!blobs.root.join(".lock").exists());
    assert!(protected.join("meta.json").exists());
    assert!(owner.join("roots.json").exists());
    assert!(!protected.join("meta.cbor").exists());
    assert!(!owner.join("roots.cbor").exists());
    assert_eq!(fs::read(destination.join(clock))?, 42u64.to_le_bytes());
    fs::remove_dir_all(blobs.object_directory(&digest)?)?;
    assert!(stage_session(&source, &session, None, keys).is_err());
    assert_eq!(destination.metadata()?.permissions().mode() & 0o777, 0o700);
    for excluded in [
        "sessions/unrelated",
        "agents/unrelated",
        "ext",
        "blobs/transcript-roots/unrelated",
    ] {
        assert!(!destination.join(excluded).exists());
    }
    assert_eq!(
        fs::read(destination.join("sessions/selected/ext/test/data"))?,
        b"state"
    );
    let target = BlobStore::new(&destination);
    assert!(target.find_storage_digest(&unrelated.key)?.is_none());
    assert_eq!(
        target.snapshot_roots(&agent)?.get(&legacy.key),
        Some(&legacy.size)
    );
    fs::remove_dir_all(target.object_directory(&digest)?)?;
    assert_eq!(
        target.probe(|k| k == &legacy.key, true)?,
        Some((legacy, b"legacy".to_vec()))
    );
    assert_eq!(
        target.probe(|k| k == &audio.key, true)?,
        Some((audio, b"audio".to_vec()))
    );
    Ok(())
}

#[test]
#[cfg(target_os = "linux")]
fn staged_checkpoints_support_live_capture_and_inactive_names_before_repair() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let source = temp.path().join("original");
    let destination = temp.path().join("copy");
    let audio = BlobDescriptor::from_bytes(b"audio", tau_proto::BlobIdentity::LegacyPayload)?;
    let session = fixture(&source, audio)?;
    let unloaded = AgentId::parse("unloaded")?;
    {
        let mut agents = AgentStore::open_fixture(source.join("agents"))?;
        // Exceed the 64-record listing repair budget.
        for i in 0..70 {
            agents.append_agent_event(
                unloaded.as_str(),
                None,
                Event::AgentDisplayNameSet(tau_proto::AgentDisplayNameSet {
                    agent_id: unloaded.clone(),
                    display_name: format!("worker {i}"),
                }),
            )?;
        }
    }
    let checkpoint = source.join("agents/unloaded/meta.json");
    fs::write(&checkpoint, b"obsolete")?;
    let nested = "agents/unloaded/ext/test/meta.json";
    fs::create_dir_all(source.join("agents/unloaded/ext/test"))?;
    fs::write(source.join(nested), b"extension")?;
    stage_session(&source, &session, None, &[])?;
    stage_session(&source, &session, Some(&destination), &[])?;
    assert_eq!(fs::read(&checkpoint)?, b"obsolete");
    assert_eq!(fs::read(destination.join(nested))?, b"extension");

    let agents = destination.join("agents");
    let owner = Arc::new(tau_core::SemanticPersistenceOwner::new(Default::default())?);
    let mut live = AgentStore::open_managed(&agents, owner)?;
    live.prepare_existing_agent("loaded")?;
    tau_core::AgentJournalSnapshot::capture(&agents, [AgentId::parse("loaded")?])?;
    let facts = AgentStore::open_lazy(&agents)?.agent_creation_facts(
        &unloaded,
        tau_core::AgentCreationFactsBudget {
            max_record_bytes: 8192,
            remaining_bytes: 16384,
        },
    )?;
    assert!(matches!(facts, tau_core::AgentCreationFacts::Available {
        display_name: Some(name), ..
    } if name == "worker 69"));
    let entries = tau_core::list_agent_entries(&agents)?;
    assert_eq!(entries.len(), 2);
    for entry in entries {
        assert_eq!(entry.status, tau_core::AgentListStatus::Fresh);
    }

    // A directory in the checkpoint slot prevents atomic replacement.
    fs::remove_file(&checkpoint)?;
    fs::create_dir(&checkpoint)?;
    let rejected = temp.path().join("rejected");
    assert!(stage_session(&source, &session, Some(&rejected), &[]).is_err());
    assert!(!rejected.exists());
    Ok(())
}

#[test]
#[cfg(target_os = "linux")]
fn staging_admits_session_provenance_like_strict_resume() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let source = temp.path().join("original");
    let audio = BlobDescriptor::from_bytes(b"audio", tau_proto::BlobIdentity::LegacyPayload)?;
    let session = fixture(&source, audio)?;
    let marker = "sessions/selected/journal-wire-protocol";
    let major = tau_proto::PROTOCOL_VERSION.major;
    let destination = temp.path().join("rejected");
    for invalid in [
        "malformed".to_owned(),
        format!("tau-journal-wire {}.0\n", major + 1),
    ] {
        fs::write(source.join(marker), invalid)?;
        for target in [None, Some(destination.as_path())] {
            let error = stage_session(&source, &session, target, &[]).expect_err("invalid marker");
            assert!(error.to_string().contains("journal wire"), "{error}");
            assert!(!destination.exists());
        }
    }

    fs::remove_file(source.join(marker))?;
    for name in ["legacy", "marked"] {
        let destination = temp.path().join(name);
        if name == "marked" {
            fs::write(
                source.join(marker),
                format!("tau-journal-wire {major}.123\n"),
            )?;
        }
        stage_session(&source, &session, None, &[])?;
        stage_session(&source, &session, Some(&destination), &[])?;
        let owner = Arc::new(tau_core::SemanticPersistenceOwner::new(Default::default())?);
        let mut store = SessionStore::open_managed(destination.join("sessions"), owner)?;
        assert_eq!(
            store.prepare_session(session.as_str(), tau_core::SessionPreparationMode::Resume)?,
            tau_core::SessionPreparationStatus::Resumed
        );
        assert_eq!(
            fs::read(destination.join(marker)).ok(),
            fs::read(source.join(marker)).ok()
        );
    }
    Ok(())
}

#[test]
fn missing_ordinary_is_reported_but_required_or_corrupt_state_blocks_publication() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let source = temp.path().join("original");
    let destination = temp.path().join("copy");
    let audio = BlobDescriptor::from_bytes(b"audio", tau_proto::BlobIdentity::LegacyPayload)?;
    let session = fixture(&source, audio.clone())?;
    let lock = File::open(source.join("sessions/selected/lock"))?;
    lock.try_lock()?;
    assert!(stage_session(&source, &session, None, &[]).is_err());
    drop(lock);
    let stage = |keys: &[BlobKey]| stage_session(&source, &session, Some(&destination), keys);
    assert!(
        stage_session(&source, &session, None, &[])?
            .missing_blobs
            .contains(&audio.key)
    );
    assert!(!source.join("blobs").exists());
    assert!(stage(std::slice::from_ref(&audio.key)).is_err());
    let blobs = BlobStore::new(&source);
    blobs.ingest(&audio, b"audio", || true)?;
    let data = blobs
        .object_directory(&blobs.storage_digest(&audio.key)?)?
        .join("data");
    fs::write(&data, b"other")?;
    assert!(stage(&[]).is_err());
    fs::write(&data, b"audio")?;
    let link = source.join("sessions/selected/ext/link");
    symlink(&source, &link)?;
    assert!(stage(&[]).is_err());
    fs::remove_file(link)?;
    fs::remove_dir_all(source.join("agents/unloaded"))?;
    assert!(
        stage_session(&source, &session, None, &[])?
            .missing_unloaded
            .contains(&AgentId::parse("unloaded")?)
    );
    fs::create_dir(source.join(".agents.retired"))?;
    File::create(source.join(".agents.retired/unloaded"))?;
    File::create(source.join(".agents.retired/unrelated"))?;
    #[cfg(target_os = "linux")]
    {
        let staged = temp.path().join("retired");
        let report = stage_session(&source, &session, Some(&staged), &[])?;
        assert!(report.retired.contains(&AgentId::parse("unloaded")?));
        assert!(staged.join(".agents.retired/unloaded").is_file());
        assert!(!staged.join(".agents.retired/unrelated").exists());
    }
    fs::remove_dir_all(source.join("agents/loaded"))?;
    assert!(stage(&[]).is_err());
    assert!(!destination.exists());
    Ok(())
}

#[test]
fn recall_archives_are_transferred_when_available_and_reported_after_expiry() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let target = tempfile::tempdir()?;
    let source = BlobStore::new(temp.path());
    let data = b"archive";
    let archive = BlobDescriptor::from_bytes(data, tau_proto::BlobIdentity::LegacyPayload)?;
    let event = Event::AgentCompactionArchiveReady(tau_proto::AgentCompactionArchiveReady {
        agent_id: AgentId::parse("selected")?,
        blob: tau_proto::CompactionRecallBlob {
            transaction_id: tau_proto::CompactionTransactionId::parse("ct-compacted")?,
            key: archive.key.clone(),
        },
    });
    let copy = || -> Result<SessionStageReport> {
        let mut references = References::new();
        collect(&event, &mut references)?;
        let mut report = SessionStageReport::default();
        transfer_references(&source, Some(target.path()), references, &mut report)?;
        Ok(report)
    };
    assert!(copy()?.missing_blobs.contains(&archive.key));
    source.ingest(&archive, data, || true)?;
    assert_eq!(copy()?.blobs, 1);
    assert_eq!(
        BlobStore::new(target.path()).probe(|key| key == &archive.key, true)?,
        Some((archive, data.to_vec()))
    );
    Ok(())
}
