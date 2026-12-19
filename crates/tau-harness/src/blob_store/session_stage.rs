//! Offline same-build transfer. Never open the source CAS for writing, even
//! to acquire its lock: the operator supplies an immutable snapshot.
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use tau_core::{AgentStore, SessionStore};
use tau_proto::{
    AgentId, BlobDescriptor, BlobError, BlobKey, BlobSize, Event, SessionId, ToolResultContentPart,
};

use super::BlobStore;

#[cfg(test)]
mod tests;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// Private inventory for the operator, including possibly sensitive missing
/// keys.
#[derive(Debug, Default, PartialEq, serde::Serialize)]
pub struct SessionStageReport {
    /// Histories included, whether currently loaded or not.
    agents: BTreeSet<AgentId>,
    /// Unloaded agents whose directories are no longer present.
    missing_unloaded: BTreeSet<AgentId>,
    /// Missing historical agents whose IDs remain permanently reserved.
    retired: BTreeSet<AgentId>,
    /// Agents with at least one record written by another session.
    shared_histories: BTreeSet<AgentId>,
    /// Histories where some writer attribution was unavailable.
    unattributed_histories: BTreeSet<AgentId>,
    /// Number of unique verified originals.
    blobs: usize,
    /// Typed references to expired or otherwise absent ordinary objects.
    missing_blobs: BTreeSet<BlobKey>,
}

/// Validate one session in a trusted quiescent state root. With a destination,
/// replay and verify a fresh selective copy before publishing it for
/// inspection. This does not switch services, start cleanup, or copy
/// user-scoped data.
pub fn stage_session(
    source: &Path,
    session: &SessionId,
    destination: Option<&Path>,
    extra: &[BlobKey],
) -> Result<SessionStageReport> {
    let source = source.canonicalize()?;
    let Some(destination) = destination else {
        return transfer(&source, session, Pass::DryRun, extra);
    };
    let parent = destination.parent().ok_or("expected a new directory")?;
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    }
    .canonicalize()?;
    if parent.starts_with(&source) || destination.try_exists()? {
        return Err("destination must be a new directory outside the source".into());
    }
    let staged = tempfile::Builder::new()
        .prefix(".tau-stage-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)?;
    let report = transfer(&source, session, Pass::Copy(staged.path()), extra)?;
    if transfer(staged.path(), session, Pass::Readback, extra)? != report {
        return Err("staged session inventory differs from source".into());
    }
    publish(staged.path(), destination)?;
    Ok(report)
}

#[cfg(target_os = "linux")]
fn publish(from: &Path, to: &Path) -> Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE)?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn publish(_: &Path, _: &Path) -> Result<()> {
    Err("atomic no-replace staging requires Linux".into())
}

/// A reference may be required by multiple agents or occur across branches.
#[derive(Default)]
struct Reference {
    /// Exact metadata expected by typed journal occurrences.
    expected: Option<BlobDescriptor>,
    /// Legacy owner manifests include sizes even for no longer visible media.
    owners: Vec<(AgentId, BlobSize)>,
    /// The operator explicitly requested this key.
    extra: bool,
}

type References = BTreeMap<BlobKey, Reference>;

enum Pass<'a> {
    DryRun,
    Copy(&'a Path),
    /// Only this pass operates on a private copy and may rebuild checkpoints.
    Readback,
}

fn transfer(
    source: &Path,
    session: &SessionId,
    pass: Pass<'_>,
    extra: &[BlobKey],
) -> Result<SessionStageReport> {
    let destination = match pass {
        Pass::Copy(root) => Some(root),
        Pass::DryRun | Pass::Readback => None,
    };
    let sessions = source.join("sessions");
    let agents = source.join("agents");
    let directory = sessions.join(session.as_str());
    require_directory(&sessions)?;
    let _lock = check_history(&directory, true)?;
    tau_core::admit_read_only_journal_directory(&directory)?;
    let mut store = SessionStore::open_lazy(&sessions)?;
    store.session_restore_events(session.as_str())?;
    let membership = store
        .load_session(session.as_str())?
        .ok_or("missing session")?;
    let ids = tau_core::read_session_ever_loaded_agents(&directory, session)?;
    copy_tree(
        &directory,
        destination
            .map(|root| root.join("sessions").join(session.as_str()))
            .as_deref(),
    )?;

    let mut report = SessionStageReport::default();
    let mut references = References::new();
    for key in extra {
        references.entry(key.clone()).or_default().extra = true;
    }
    let blobs = offline_store(source)?;
    for id in ids {
        let path = agents.join(id.as_str());
        if !super::transcript_roots::path_present(&path)? && !membership.contains_agent(&id) {
            if transfer_tombstone(&agents, &id, destination)? {
                report.retired.insert(id.clone());
            }
            report.missing_unloaded.insert(id);
            continue;
        }
        require_directory(&agents)?;
        let _agent_lock = check_history(&path, false)?;
        if tau_core::retired_agent_tombstone(&agents, &id).try_exists()?
            || tau_core::read_agent_creation_record(&agents, &id)?.is_none()
        {
            return Err(format!("missing or retired history for {id}").into());
        }
        let records = match pass {
            Pass::Readback => tau_core::replay_staged_agent(&agents, &id)?,
            Pass::DryRun | Pass::Copy(_) => {
                AgentStore::open_lazy(&agents)?.agent_events(id.as_str())?
            }
        };
        for record in records {
            match record.trace_origin {
                None => {
                    report.unattributed_histories.insert(id.clone());
                }
                Some(origin) if origin.session_id != *session => {
                    report.shared_histories.insert(id.clone());
                }
                _ => {}
            }
            collect(&record.event, &mut references)?;
        }
        for (key, size) in blobs.snapshot_roots(&id)? {
            references
                .entry(key)
                .or_default()
                .owners
                .push((id.clone(), size));
        }
        copy_tree(
            &path,
            destination
                .map(|root| root.join("agents").join(id.as_str()))
                .as_deref(),
        )?;
        report.agents.insert(id);
    }
    transfer_references(&blobs, destination, references, &mut report)?;
    Ok(report)
}

/// Preserve the source's permanent reservation for a retired historical ID.
fn transfer_tombstone(agents: &Path, id: &AgentId, destination: Option<&Path>) -> Result<bool> {
    let path = tau_core::retired_agent_tombstone(agents, id);
    if !super::transcript_roots::path_present(&path)? {
        return Ok(false);
    }
    require_directory(&tau_core::retired_agents_dir(agents))?;
    let metadata = path.symlink_metadata()?;
    if !metadata.is_file() || metadata.len() != 0 {
        return Err(format!("invalid tombstone for {id}").into());
    }
    if let Some(root) = destination {
        let target = root.join("agents");
        fs::create_dir_all(tau_core::retired_agents_dir(&target))?;
        File::create_new(tau_core::retired_agent_tombstone(&target, id))?;
    }
    Ok(true)
}

fn transfer_references(
    blobs: &BlobStore,
    destination: Option<&Path>,
    references: References,
    report: &mut SessionStageReport,
) -> Result<()> {
    let target = destination.map(offline_store).transpose()?;
    for (key, reference) in references {
        if transfer_blob(blobs, target.as_ref(), &key, reference)
            .map_err(|error| format!("{key}: {error}"))?
        {
            report.blobs += 1;
        } else {
            report.missing_blobs.insert(key);
        }
    }
    Ok(())
}

fn require_directory(path: &Path) -> Result<()> {
    if !path.symlink_metadata()?.is_dir() {
        return Err(format!("expected directory: {}", path.display()).into());
    }
    Ok(())
}

/// Reject active writers even though this check cannot replace quiescing all
/// writers (in particular GC and user-scoped extensions).
fn check_history(path: &Path, session: bool) -> Result<File> {
    require_directory(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let regular = |name: &str| -> Result<()> {
        if !path.join(name).symlink_metadata()?.is_file() {
            return Err(format!("expected regular file: {}", path.join(name).display()).into());
        }
        Ok(())
    };
    regular("lock")?;
    let lock = File::open(path.join("lock"))?;
    lock.try_lock_shared()
        .map_err(|e| format!("cannot lock {}: {e}", path.display()))?;
    regular("events.cbor")?;
    if session {
        regular("restore-events.cbor")?;
        regular("meta.json")?;
        serde_json::from_reader::<_, tau_core::SessionMeta>(File::open(path.join("meta.json"))?)?;
    }
    Ok(lock)
}

/// Validate the same entries in a dry run. Never dereference extension
/// symlinks.
fn copy_tree(source: &Path, destination: Option<&Path>) -> Result<()> {
    if let Some(path) = destination {
        fs::create_dir_all(path)?;
    }
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let target = destination.map(|dir| dir.join(entry.file_name()));
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree(&entry.path(), target.as_deref())?;
        } else if kind.is_file() {
            if let Some(path) = target {
                fs::copy(entry.path(), path)?;
            }
        } else {
            return Err(format!("unsupported state entry: {}", entry.path().display()).into());
        }
    }
    Ok(())
}

fn collect(event: &Event, references: &mut References) -> Result<()> {
    let archive = match event {
        Event::AgentCompactionArchiveReady(ready) => Some(&ready.blob),
        Event::AgentPromptStarted(started) => started.compaction_recall_blob.as_ref(),
        _ => None,
    };
    if let Some(archive) = archive {
        references.entry(archive.key.clone()).or_default();
        return Ok(());
    }
    let mut add = |descriptor: &BlobDescriptor| -> Result<()> {
        let expected = &mut references
            .entry(descriptor.key.clone())
            .or_default()
            .expected;
        if expected.get_or_insert_with(|| descriptor.clone()) != descriptor {
            return Err(BlobError::Integrity.into());
        }
        Ok(())
    };
    let parts = match event {
        Event::ProviderToolResult(result) | Event::ToolResult(result) => &result.provider_content,
        Event::ToolBackgroundResult(result) => &result.provider_content,
        Event::AgentCompacted(compacted) => {
            for part in compacted
                .replacement_window
                .iter()
                .flat_map(tau_proto::ContextItem::provider_content)
            {
                if let Some(descriptor) = part.descriptor() {
                    add(descriptor)?;
                }
            }
            return Ok(());
        }
        _ => {
            let content = match event {
                Event::AgentPromptSubmitted(prompt) => prompt.internal_content.as_ref(),
                Event::AgentPromptSteered(prompt) => prompt.internal_content.as_ref(),
                _ => None,
            };
            if let Some(audio) = content.and_then(tau_proto::InternalPromptContent::audio) {
                add(&audio.blob)?;
            }
            return Ok(());
        }
    };
    parts
        .iter()
        .filter_map(ToolResultContentPart::descriptor)
        .try_for_each(add)
}

fn offline_store(path: &Path) -> Result<BlobStore> {
    let mut store = BlobStore::new(path);
    if super::transcript_roots::path_present(&store.root)? {
        require_directory(&store.root)?;
    }
    store.max_bytes = tau_proto::BLOB_MAX_BYTES;
    Ok(store)
}

fn transfer_blob(
    source: &BlobStore,
    destination: Option<&BlobStore>,
    key: &BlobKey,
    reference: Reference,
) -> std::result::Result<bool, BlobError> {
    let Some((descriptor, bytes)) = source.probe_snapshot(|k| k == key, true)? else {
        if reference.extra || !reference.owners.is_empty() {
            return Err(BlobError::NotFound);
        }
        return Ok(false);
    };
    if reference
        .expected
        .is_some_and(|expected| expected != descriptor)
        || reference
            .owners
            .iter()
            .any(|(_, size)| *size != descriptor.size)
    {
        return Err(BlobError::Integrity);
    }
    if let Some(target) = destination {
        target.ingest(&descriptor, &bytes, || true)?;
        drop(bytes);
        for (owner, _) in reference.owners {
            target.retain_transcript_blob(&owner, &descriptor)?;
        }
    }
    Ok(true)
}
