//! Shared snapshot checks for harness and local operator papercut archival.

use std::fs;
use std::io::{self, ErrorKind};
use std::path::Path;

/// Computes the opaque generation of the exact bytes read from active storage.
pub fn snapshot_generation(contents: &[u8]) -> String {
    blake3::hash(contents).to_hex().to_string()
}

/// Checks the syntax of a generation returned by list.
pub fn is_snapshot_generation(generation: &str) -> bool {
    generation.len() == 64
        && generation
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Error from attempting to archive a locked papercut snapshot.
#[derive(Debug)]
pub enum SnapshotArchiveError {
    /// The active bytes no longer match the reviewed generation.
    GenerationMismatch,
    /// Inspecting the candidate archive path failed.
    Inspect(io::Error),
    /// Renaming or syncing the archive failed.
    Rename(io::Error),
}

/// Archives the active reporter file only when its bytes match the reviewed
/// generation. `contents` must come from the active file under the same
/// User-scope directory lock, which the caller holds through this operation.
/// `None` denotes absent storage; matching that snapshot does not create an
/// archive. `rename` moves the file to the supplied unused name and persists
/// that change. Returns the archive's filename, relative to `root`, when an
/// archive was created.
pub fn archive_matching_snapshot(
    root: &Path,
    contents: Option<&[u8]>,
    expected_generation: &str,
    mut rename: impl FnMut(&Path, &Path) -> io::Result<()>,
) -> Result<Option<String>, SnapshotArchiveError> {
    if blake3::hash(contents.unwrap_or_default()).to_hex().as_str() != expected_generation {
        return Err(SnapshotArchiveError::GenerationMismatch);
    }
    if contents.is_none() {
        return Ok(None);
    }
    let file = root.join(tau_proto::PAPERCUT_FILE_NAME);
    for index in 1_u64.. {
        let name = format!("{}{index:016}.jsonl", tau_proto::PAPERCUT_ARCHIVE_PREFIX);
        let archive = root.join(&name);
        match fs::symlink_metadata(&archive) {
            Ok(_) => continue,
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(SnapshotArchiveError::Inspect(error)),
        }
        match rename(&file, &archive) {
            Ok(()) => return Ok(Some(name)),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(SnapshotArchiveError::Rename(error)),
        }
    }
    unreachable!("u64 archive namespace cannot be exhausted in practice")
}
