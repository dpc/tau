//! Shared locked session detachment boundary for retention and startup reset.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::{fs, io};

use tau_proto::SessionId;

static DETACH_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Returns the sibling staging root consumed by ordinary session cleanup.
pub fn detached_sessions_dir(sessions_dir: &Path) -> PathBuf {
    let mut name = OsString::from(".");
    name.push(
        sessions_dir
            .file_name()
            .unwrap_or_else(|| OsStr::new("sessions")),
    );
    name.push(".cleanup");
    sessions_dir.with_file_name(name)
}

/// Detaches one session while its caller retains the existing durable lock.
///
/// The inner result distinguishes an already-renamed tree from a durable
/// detach. Callers must not remove that tree or create replacement state until
/// both directory boundaries have synchronized successfully.
pub fn detach_session_dir(
    sessions_dir: &Path,
    session_path: &Path,
    session_id: &SessionId,
    expected_directory: &fs::Metadata,
    sync: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> io::Result<(PathBuf, io::Result<()>)> {
    let staging = detached_sessions_dir(sessions_dir);
    prepare_staging_directory(&staging, sync)?;
    loop {
        if !same_directory(session_path, expected_directory)? {
            return Err(io::Error::other("session directory changed before detach"));
        }
        let suffix = DETACH_COUNTER.fetch_add(1, Ordering::Relaxed);
        let target = staging.join(format!(
            "{}-{}-{suffix}",
            session_id.as_str(),
            std::process::id()
        ));
        match fs::rename(session_path, &target) {
            Ok(()) => {
                let durability = sync_detach_boundary(sessions_dir, &staging, sync);
                return Ok((target, durability));
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
}

/// Revalidates the selected directory after staging preparation under its lock.
fn same_directory(path: &Path, expected: &fs::Metadata) -> io::Result<bool> {
    let current = fs::symlink_metadata(path)?;
    if !current.is_dir() || current.file_type().is_symlink() {
        return Ok(false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        Ok(expected.dev() == current.dev() && expected.ino() == current.ino())
    }
    #[cfg(not(unix))]
    {
        Ok(expected.modified().ok() == current.modified().ok())
    }
}

/// Creates or validates a staging directory and durably publishes its name.
pub fn prepare_staging_directory(
    staging: &Path,
    sync: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> io::Result<()> {
    match fs::symlink_metadata(staging) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "staging root is not a real directory",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => fs::create_dir(staging)?,
        Err(error) => return Err(error),
    }
    let parent = staging
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "staging root has no parent"))?;
    sync(parent)?;
    sync(staging)
}

/// Makes the destination durable before committing removal of the source name.
pub fn sync_detach_boundary(
    source: &Path,
    staging: &Path,
    sync: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> io::Result<()> {
    sync(staging)?;
    sync(source)
}
