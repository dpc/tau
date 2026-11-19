//! Best-effort startup cleanup for expired unreferenced durable agents.

mod age;
#[cfg(test)]
mod tests;

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use fs2::FileExt as _;
use tau_proto::AgentId;

use crate::artifact_store::ArtifactStore;

static CLEANUP_PATH_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Aggregate content-free counters from one agent cleanup pass.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct AgentCleanupSummary {
    /// Real valid-ID agent directories inspected.
    pub(crate) scanned: u64,
    /// Candidates retained because a lock was held.
    pub(crate) skipped_locked: u64,
    /// Candidates retained because a surviving session references them.
    pub(crate) skipped_referenced: u64,
    /// Candidates retained because exact eligibility was unavailable.
    pub(crate) skipped_invalid: u64,
    /// Agent directories atomically detached.
    pub(crate) detached: u64,
    /// Detached directories recursively removed.
    pub(crate) removed: u64,
    /// Candidate or staging operations that failed.
    pub(crate) failures: u64,
}

/// Shared immutable authority for candidate-specific cleanup decisions.
struct AgentCleanupContext<'a> {
    /// Global durable agent root.
    agents_dir: &'a Path,
    /// Required minimum age for both clocks.
    retention: Duration,
    /// One wall-clock snapshot shared by the pass.
    now: SystemTime,
}

struct AgentCleanupHooks<'a> {
    /// Deterministic cut immediately before the candidate-specific reference
    /// scan.
    before_rescan: &'a mut dyn FnMut(&AgentId),
    /// Tombstone publication operation.
    create_tombstone: &'a mut dyn FnMut(&Path, &AgentId) -> io::Result<()>,
    /// Atomic detach rename operation.
    rename: &'a mut dyn FnMut(&Path, &Path) -> io::Result<()>,
    /// Detached-tree recursive removal operation.
    remove_dir: &'a mut dyn FnMut(&Path) -> io::Result<()>,
    /// Exact directory durability operation.
    sync_directory: &'a mut dyn FnMut(&Path) -> io::Result<()>,
}

/// Finalizes prior committed detaches regardless of the current policy.
pub(crate) fn finalize_detached_agents(agents_dir: &Path) -> AgentCleanupSummary {
    finalize_detached_agents_with(
        agents_dir,
        |path| fs::remove_dir_all(path),
        crate::retention_fs::sync_directory,
    )
}

fn finalize_detached_agents_with(
    agents_dir: &Path,
    mut remove_dir: impl FnMut(&Path) -> io::Result<()>,
    mut sync_directory: impl FnMut(&Path) -> io::Result<()>,
) -> AgentCleanupSummary {
    let mut summary = AgentCleanupSummary::default();
    let cleanup_dir = detached_agents_dir(agents_dir);
    let entries = match fs::read_dir(&cleanup_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return summary,
        Err(error) => {
            summary.failures += 1;
            tracing::warn!(
                target: "tau_harness::retention_cleanup",
                path = %cleanup_dir.display(),
                %error,
                "failed to list detached agent staging"
            );
            return summary;
        }
    };
    for entry in entries {
        let path = match entry {
            Ok(entry) => entry.path(),
            Err(error) => {
                summary.failures += 1;
                tracing::warn!(target: "tau_harness::retention_cleanup", %error, "failed to inspect detached agent staging entry");
                continue;
            }
        };
        if let Err(error) =
            crate::retention_fs::sync_detach_boundary(agents_dir, &cleanup_dir, &mut sync_directory)
        {
            summary.failures += 1;
            tracing::warn!(
                target: "tau_harness::retention_cleanup",
                path = %path.display(),
                %error,
                "failed to commit detached agent staging boundary"
            );
            continue;
        }
        match crate::retention_fs::remove_staged_tree(
            &path,
            &cleanup_dir,
            &mut remove_dir,
            &mut sync_directory,
        ) {
            Ok(()) => {
                summary.removed += 1;
                // The generated suffix locates an owner; the permanent
                // tombstone and absent live tree remain required authority.
                if let Some(agent_id) = detached_agent_id(&path) {
                    release_artifact_roots(agents_dir, &agent_id, &mut summary);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                summary.failures += 1;
                tracing::warn!(
                    target: "tau_harness::retention_cleanup",
                    path = %path.display(),
                    %error,
                    "failed to remove detached agent directory"
                );
            }
        }
    }
    summary
}

/// Removes expired agents only when exact age and surviving-session authority
/// agree.
pub(crate) fn cleanup_agents(
    agents_dir: &Path,
    sessions_dir: &Path,
    retention: Duration,
    now: SystemTime,
) -> AgentCleanupSummary {
    let mut before_rescan = |_: &AgentId| {};
    let mut create_tombstone =
        |agents_dir: &Path, agent_id: &AgentId| create_tombstone(agents_dir, agent_id);
    let mut rename = |source: &Path, destination: &Path| fs::rename(source, destination);
    let mut remove_dir = |path: &Path| fs::remove_dir_all(path);
    let mut sync_directory = |path: &Path| crate::retention_fs::sync_directory(path);
    cleanup_agents_with_hooks(
        agents_dir,
        sessions_dir,
        retention,
        now,
        AgentCleanupHooks {
            before_rescan: &mut before_rescan,
            create_tombstone: &mut create_tombstone,
            rename: &mut rename,
            remove_dir: &mut remove_dir,
            sync_directory: &mut sync_directory,
        },
    )
}

#[cfg(test)]
fn cleanup_agents_with_before_rescan(
    agents_dir: &Path,
    sessions_dir: &Path,
    retention: Duration,
    now: SystemTime,
    before_rescan: impl FnMut(&AgentId),
) -> AgentCleanupSummary {
    let mut before_rescan = before_rescan;
    let mut create_tombstone =
        |agents_dir: &Path, agent_id: &AgentId| create_tombstone(agents_dir, agent_id);
    let mut rename = |source: &Path, destination: &Path| fs::rename(source, destination);
    let mut remove_dir = |path: &Path| fs::remove_dir_all(path);
    let mut sync_directory = |path: &Path| crate::retention_fs::sync_directory(path);
    cleanup_agents_with_hooks(
        agents_dir,
        sessions_dir,
        retention,
        now,
        AgentCleanupHooks {
            before_rescan: &mut before_rescan,
            create_tombstone: &mut create_tombstone,
            rename: &mut rename,
            remove_dir: &mut remove_dir,
            sync_directory: &mut sync_directory,
        },
    )
}

fn cleanup_agents_with_hooks(
    agents_dir: &Path,
    sessions_dir: &Path,
    retention: Duration,
    now: SystemTime,
    mut hooks: AgentCleanupHooks<'_>,
) -> AgentCleanupSummary {
    let mut summary = AgentCleanupSummary::default();
    let mut references = match tau_core::SessionRetentionReferences::capture(sessions_dir) {
        Ok(references) => references,
        Err(error) => {
            summary.failures += 1;
            tracing::warn!(
                target: "tau_harness::retention_cleanup",
                %error,
                "canonical session uncertainty aborted agent cleanup"
            );
            return summary;
        }
    };
    let context = AgentCleanupContext {
        agents_dir,
        retention,
        now,
    };
    let entries = match fs::read_dir(agents_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return summary,
        Err(error) => {
            summary.failures += 1;
            tracing::warn!(target: "tau_harness::retention_cleanup", %error, "failed to list agents for cleanup");
            return summary;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                summary.failures += 1;
                tracing::warn!(target: "tau_harness::retention_cleanup", %error, "failed to inspect agent entry");
                continue;
            }
        };
        let Ok(file_type) = entry.file_type() else {
            summary.failures += 1;
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(ToOwned::to_owned) else {
            continue;
        };
        let Ok(agent_id) = AgentId::parse(name) else {
            continue;
        };
        let Ok(directory_metadata) = entry.metadata() else {
            summary.failures += 1;
            continue;
        };
        summary.scanned += 1;
        if references.contains(&agent_id) {
            summary.skipped_referenced += 1;
            continue;
        }
        if let Err(error) = consider_agent(
            &context,
            &entry.path(),
            &directory_metadata,
            &agent_id,
            &mut references,
            &mut summary,
            &mut hooks,
        ) {
            summary.failures += 1;
            tracing::warn!(
                target: "tau_harness::retention_cleanup",
                %agent_id,
                %error,
                "canonical session uncertainty aborted agent cleanup"
            );
            break;
        }
    }
    summary
}

fn consider_agent(
    context: &AgentCleanupContext<'_>,
    agent_dir: &Path,
    directory_metadata: &fs::Metadata,
    agent_id: &AgentId,
    references: &mut tau_core::SessionRetentionReferences,
    summary: &mut AgentCleanupSummary,
    hooks: &mut AgentCleanupHooks<'_>,
) -> Result<(), tau_core::SessionStoreError> {
    let lock = match try_lock_existing(&agent_dir.join("lock")) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            summary.skipped_locked += 1;
            return Ok(());
        }
        Err(error) => {
            summary.skipped_invalid += 1;
            tracing::warn!(target: "tau_harness::retention_cleanup", %agent_id, %error, "agent is ineligible for cleanup");
            return Ok(());
        }
    };
    if !path_still_names_directory(agent_dir, directory_metadata) {
        summary.skipped_invalid += 1;
        return Ok(());
    }
    let old = |time| expired(context.now, time, context.retention);
    let evidence = match age::AgeEvidence::capture(agent_dir, old) {
        Ok(Some(evidence)) => evidence,
        Ok(None) => return Ok(()),
        Err(error) => {
            note_inspection_error(agent_id, error, summary);
            return Ok(());
        }
    };
    (hooks.before_rescan)(agent_id);
    references.refresh()?;
    if references.contains(agent_id) {
        summary.skipped_referenced += 1;
        return Ok(());
    }
    if !path_still_names_directory(agent_dir, directory_metadata) {
        summary.skipped_invalid += 1;
        return Ok(());
    }
    match evidence.still_expired(agent_dir, old) {
        Ok(true) => {}
        Ok(false) => return Ok(()),
        Err(error) => {
            note_inspection_error(agent_id, error, summary);
            return Ok(());
        }
    }
    if !lock_still_named(agent_dir, &lock) {
        summary.skipped_invalid += 1;
        return Ok(());
    }
    if let Err(error) = (hooks.create_tombstone)(context.agents_dir, agent_id) {
        summary.failures += 1;
        tracing::warn!(target: "tau_harness::retention_cleanup", %agent_id, %error, "failed to commit retired agent id");
        return Ok(());
    }
    if !path_still_names_directory(agent_dir, directory_metadata)
        || !lock_still_named(agent_dir, &lock)
    {
        summary.skipped_invalid += 1;
        return Ok(());
    }
    let (detached, durability) = match detach_agent_dir_with(
        context.agents_dir,
        agent_dir,
        agent_id,
        hooks.rename,
        hooks.sync_directory,
    ) {
        Ok(path) => path,
        Err(error) => {
            summary.failures += 1;
            tracing::warn!(target: "tau_harness::retention_cleanup", %agent_id, %error, "failed to detach expired agent");
            return Ok(());
        }
    };
    summary.detached += 1;
    if let Err(error) = durability {
        summary.failures += 1;
        tracing::warn!(target: "tau_harness::retention_cleanup", path = %detached.display(), %error, "failed to commit detached agent staging boundary");
        return Ok(());
    }
    match crate::retention_fs::remove_staged_tree(
        &detached,
        &detached_agents_dir(context.agents_dir),
        hooks.remove_dir,
        hooks.sync_directory,
    ) {
        Ok(()) => {
            summary.removed += 1;
            release_artifact_roots(context.agents_dir, agent_id, summary);
        }
        Err(error) => {
            summary.failures += 1;
            tracing::warn!(target: "tau_harness::retention_cleanup", path = %detached.display(), %error, "failed to remove detached agent");
        }
    }
    Ok(())
}

fn note_inspection_error(id: &AgentId, error: io::Error, summary: &mut AgentCleanupSummary) {
    summary.skipped_invalid += 1;
    tracing::warn!(target: "tau_harness::retention_cleanup", %id, %error, "could not inspect agent age; retrying next pass");
}

fn lock_still_named(agent_dir: &Path, lock: &File) -> bool {
    let Ok(opened) = lock.metadata() else {
        return false;
    };
    let Ok(current) = fs::symlink_metadata(agent_dir.join("lock")) else {
        return false;
    };
    current.is_file() && same_identity(&opened, &current)
}

fn expired(now: SystemTime, timestamp: SystemTime, retention: Duration) -> bool {
    now.duration_since(timestamp)
        .is_ok_and(|age| retention <= age)
}

fn try_lock_existing(path: &Path) -> io::Result<Option<File>> {
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "lock is not a file",
        ));
    }
    match file.try_lock_exclusive() {
        Ok(()) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(error) => Err(error),
    }
}

fn path_still_names_directory(path: &Path, opened: &fs::Metadata) -> bool {
    let Ok(current) = fs::symlink_metadata(path) else {
        return false;
    };
    if current.file_type().is_symlink() || !current.is_dir() {
        return false;
    }
    same_identity(opened, &current)
}

fn same_identity(opened: &fs::Metadata, current: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        opened.dev() == current.dev() && opened.ino() == current.ino()
    }
    #[cfg(not(unix))]
    {
        opened.modified().ok() == current.modified().ok()
    }
}

fn create_tombstone(agents_dir: &Path, agent_id: &AgentId) -> io::Result<()> {
    create_tombstone_with(
        agents_dir,
        agent_id,
        create_new_tombstone,
        File::sync_all,
        |_, directory| directory.sync_all(),
    )
}

fn create_tombstone_with(
    agents_dir: &Path,
    agent_id: &AgentId,
    mut create_new: impl FnMut(&Path) -> io::Result<File>,
    mut sync_file: impl FnMut(&File) -> io::Result<()>,
    mut sync_directory: impl FnMut(&Path, &File) -> io::Result<()>,
) -> io::Result<()> {
    let retired_dir = tau_core::retired_agents_dir(agents_dir);
    match fs::symlink_metadata(&retired_dir) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "retired agent root is not a real directory",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => fs::create_dir(&retired_dir)?,
        Err(error) => return Err(error),
    }
    #[cfg(unix)]
    fs::set_permissions(&retired_dir, fs::Permissions::from_mode(0o700))?;
    let path = tau_core::retired_agent_tombstone(agents_dir, agent_id);
    let file = match create_new(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            open_existing_tombstone(&path)?
        }
        Err(error) => return Err(error),
    };
    if file.metadata()?.len() != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "retired agent tombstone is not empty",
        ));
    }
    sync_file(&file)?;
    sync_directory(&retired_dir, &open_directory_nofollow(&retired_dir)?)?;
    if let Some(parent) = retired_dir.parent() {
        sync_directory(parent, &open_directory_nofollow(parent)?)?;
    }
    Ok(())
}

fn create_new_tombstone(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)
}

fn open_existing_tombstone(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "retired agent tombstone is not a regular file",
        ));
    }
    Ok(file)
}

fn open_directory_nofollow(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    options.open(path)
}

fn detach_agent_dir_with(
    agents_dir: &Path,
    path: &Path,
    agent_id: &AgentId,
    rename: &mut dyn FnMut(&Path, &Path) -> io::Result<()>,
    sync_directory: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> io::Result<(PathBuf, io::Result<()>)> {
    let cleanup_dir = detached_agents_dir(agents_dir);
    crate::retention_fs::prepare_staging_directory(&cleanup_dir, sync_directory)?;
    loop {
        let suffix = CLEANUP_PATH_COUNTER.fetch_add(1, Ordering::Relaxed);
        let detached = cleanup_dir.join(format!(
            "{}-{}-{suffix}",
            agent_id.as_str(),
            std::process::id()
        ));
        match rename(path, &detached) {
            Ok(()) => {
                let durability = crate::retention_fs::sync_detach_boundary(
                    agents_dir,
                    &cleanup_dir,
                    sync_directory,
                );
                return Ok((detached, durability));
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
}

fn detached_agents_dir(agents_dir: &Path) -> PathBuf {
    let mut name = OsString::from(".");
    name.push(
        agents_dir
            .file_name()
            .unwrap_or_else(|| OsStr::new("agents")),
    );
    name.push(".cleanup");
    agents_dir.with_file_name(name)
}

/// Recovers an owner only from the exact generated `<agent>-<pid>-<counter>`
/// name.
fn detached_agent_id(path: &Path) -> Option<AgentId> {
    let mut parts = path.file_name()?.to_str()?.rsplitn(3, '-');
    parts.next()?.parse::<u64>().ok()?;
    parts.next()?.parse::<u32>().ok()?;
    AgentId::parse(parts.next()?).ok()
}

/// Releases CAS protection after successful durable staged-history deletion.
///
/// Failures leave conservative orphan roots, including a crash between deletion
/// and this call. No later inference from an absent history alone releases
/// roots.
fn release_artifact_roots(
    agents_dir: &Path,
    agent_id: &AgentId,
    summary: &mut AgentCleanupSummary,
) {
    let result = (|| {
        let state = agents_dir
            .parent()
            .ok_or_else(|| io::Error::other("missing agent store parent"))?;
        // Legacy histories have no roots. An absent directory only skips
        // reclamation; it never authorizes deleting another owner's roots.
        match fs::symlink_metadata(
            state
                .join("artifacts/transcript-roots")
                .join(agent_id.as_str()),
        ) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Ok(_) => {}
            Err(error) => return Err(error),
        }
        match fs::symlink_metadata(agents_dir.join(agent_id.as_str())) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Ok(_) => return Err(io::Error::other("agent history still exists")),
            Err(error) => return Err(error),
        }
        let tombstone =
            open_existing_tombstone(&tau_core::retired_agent_tombstone(agents_dir, agent_id))?;
        if tombstone.metadata()?.len() != 0 {
            return Err(io::Error::other("retired agent tombstone is not empty"));
        }
        ArtifactStore::new(state)
            .release_deleted_transcript(agent_id)
            .map_err(io::Error::other)
    })();
    if let Err(error) = result {
        summary.failures += 1;
        tracing::warn!(
            target: "tau_harness::retention_cleanup",
            %agent_id,
            %error,
            "retaining artifact roots after agent deletion"
        );
    }
}
