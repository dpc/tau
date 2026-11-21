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

pub(super) fn write_json(path: &Path, value: &impl Serialize) -> Result<(), BlobError> {
    write_synced(
        path,
        &serde_json::to_vec(value).map_err(|_| BlobError::Integrity)?,
    )
}

pub(super) fn replace_json(path: &Path, value: &impl Serialize) -> Result<(), BlobError> {
    let parent = path.parent().ok_or(BlobError::Io)?;
    // One fixed temporary per record directory bounds interrupted replacements.
    // The stable store lock serializes writers and cleanup across processes.
    let next = parent.join(".metadata-next");
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&next)
        .map_err(io_error)?;
    serde_json::to_writer(&mut file, value).map_err(|_| BlobError::Io)?;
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
