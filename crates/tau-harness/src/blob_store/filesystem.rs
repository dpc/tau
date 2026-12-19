//! Bounded private-file primitives used only by the blob worker.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;

use serde::Serialize;
use tau_proto::{BLOB_MAX_BYTES, BlobDescriptor, BlobError};

pub(super) fn new_id() -> String {
    format!("{:032x}", rand::random::<u128>())
}

pub(super) fn private_dir(path: &Path) -> Result<(), BlobError> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(io_error)
}

pub(super) fn io_error(error: io::Error) -> BlobError {
    if error.kind() == io::ErrorKind::NotFound {
        BlobError::Unavailable
    } else {
        BlobError::Io
    }
}

pub(super) fn sync_dir(path: &Path) -> Result<(), BlobError> {
    File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(io_error)
}

pub(super) fn write_synced(path: &Path, bytes: &[u8]) -> Result<(), BlobError> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(io_error)?;
    file.write_all(bytes).map_err(io_error)?;
    file.sync_all().map_err(io_error)
}

#[cfg(test)]
pub(super) fn write_json(path: &Path, value: &impl Serialize) -> Result<(), BlobError> {
    write_synced(
        path,
        &serde_json::to_vec(value).map_err(|_| BlobError::Integrity)?,
    )
}

/// Only the exclusive store lock allows lazy conversion.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Access {
    ReadOnly,
    Exclusive,
}

/// Read exactly one bounded record. Only genuine absence permits JSON.
pub(super) fn read_record<T: serde::de::DeserializeOwned + Serialize>(
    path: &Path,
    limit: u64,
    access: Access,
    decode_legacy: impl FnOnce(&[u8]) -> Result<T, BlobError>,
    valid: impl FnOnce(&T) -> bool,
) -> Result<T, BlobError> {
    use super::transcript_roots::{path_present, read_regular};
    let legacy = path.with_extension("json");
    let old = if path_present(path)? {
        None
    } else {
        match read_regular(&legacy, limit) {
            Ok(bytes) => Some(decode_legacy(&bytes)?),
            // Unlocked listing can race conversion between the CBOR
            // presence check and JSON open. Retry CBOR exactly once.
            Err(BlobError::Unavailable) if access == Access::ReadOnly => None,
            Err(error) => return Err(error),
        }
    };
    let current = old.is_none();
    let value = if let Some(value) = old {
        value
    } else {
        let bytes = read_regular(path, limit)?;
        let mut input = bytes.as_slice();
        if !matches!(input.first(), Some(0xa0..=0xbf)) {
            return Err(BlobError::Integrity);
        }
        let value = ciborium::from_reader(&mut input).map_err(|_| BlobError::Integrity)?;
        if !input.is_empty() {
            return Err(BlobError::Integrity);
        }
        value
    };
    if !valid(&value) {
        return Err(BlobError::Integrity);
    }
    if access == Access::Exclusive && (!current || path_present(&legacy)?) {
        // Publish the unchanged record before retiring JSON. On a retry
        // with both names visible, repair any interrupted directory sync.
        let parent = path.parent().ok_or(BlobError::Io)?;
        if current {
            sync_dir(parent)?;
        } else {
            replace_record(path, &value, limit)?;
        }
        fs::remove_file(legacy).map_err(io_error)?;
        sync_dir(parent)?;
    }
    Ok(value)
}

/// Encode before publication so the reader's byte limit also bounds new
/// records.
pub(super) fn encode_record(value: &impl Serialize, limit: u64) -> Result<Vec<u8>, BlobError> {
    let mut bytes = Vec::new();
    ciborium::into_writer(value, &mut bytes).map_err(|_| BlobError::Integrity)?;
    if bytes.len() as u64 > limit {
        return Err(BlobError::Invalid);
    }
    Ok(bytes)
}

/// Atomically replace one private record under the exclusive store lock.
pub(super) fn replace_record(
    path: &Path,
    value: &impl Serialize,
    limit: u64,
) -> Result<(), BlobError> {
    let bytes = encode_record(value, limit)?;
    replace_synced(path, &bytes)
}

/// Durably publish pre-encoded bytes.
pub(super) fn replace_synced(path: &Path, bytes: &[u8]) -> Result<(), BlobError> {
    let parent = path.parent().ok_or(BlobError::Io)?;
    // One fixed temporary per record directory bounds interrupted replacements.
    // The stable store lock serializes writers and cleanup across processes.
    let next = parent.join(".metadata-next");
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .mode(0o600)
        .open(&next)
        .map_err(io_error)?;
    file.write_all(bytes).map_err(io_error)?;
    file.sync_all().map_err(io_error)?;
    fs::rename(next, path).map_err(io_error)?;
    sync_dir(parent)
}

pub(super) fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, BlobError> {
    let mut bytes = Vec::new();
    File::open(path)
        .map_err(io_error)?
        .take(4097)
        .read_to_end(&mut bytes)
        .map_err(io_error)?;
    if bytes.len() > 4096 {
        return Err(BlobError::Integrity);
    }
    serde_json::from_slice(&bytes).map_err(|_| BlobError::Integrity)
}

pub(super) fn read_bounded(path: &Path) -> Result<Vec<u8>, BlobError> {
    let mut bytes = Vec::new();
    File::open(path)
        .map_err(io_error)?
        .take(BLOB_MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(io_error)?;
    if bytes.len() as u64 > BLOB_MAX_BYTES {
        return Err(BlobError::Integrity);
    }
    Ok(bytes)
}

pub(super) fn verify(descriptor: &BlobDescriptor, bytes: &[u8]) -> Result<(), BlobError> {
    descriptor.verify(bytes)
}
