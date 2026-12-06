//! Shared immutable originals and retry receipts, outside semantic persistence.
//!
//! `SPEC-shared-blobs` governs the cross-component contract. All operations
//! run on the blob worker, never on the event publication owner.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use fs2::FileExt;
use tau_proto::{
    BLOB_CHUNK_BYTES, BLOB_MAX_BYTES, BlobDescriptor, BlobError, BlobKey, BlobOp, BlobReadId,
    BlobUploadId, BlobValue, blob_identifier,
};

mod cleanup;
pub(crate) use cleanup::BlobCleanupReport;
mod filesystem;
#[cfg(test)]
mod identity_tests;
mod listing;
mod metadata;
#[cfg(test)]
mod migration_tests;
mod reader;
mod receipt;
mod storage_digest;
#[cfg(test)]
mod tests;
mod transcript_objects;
mod transcript_roots;
#[cfg(test)]
pub(crate) use tests::put as put_fixture;
mod upload;

use filesystem::*;
use metadata::Metadata;
use reader::Reader;
use receipt::Receipt;
use storage_digest::StorageDigest;
use upload::Upload;

/// Maximum simultaneously open uploads and reads in one harness.
const TRANSFER_LIMIT: usize = 8;
/// Non-renewable transfer lifetime; chunk traffic cannot extend it.
const TRANSFER_LIFETIME: Duration = Duration::from_secs(120);
/// Completed or interrupted finalization receipts remain retryable for one day.
const RECEIPT_LIFETIME: u64 = 24 * 60 * 60;

/// Worker-owned state; construction itself performs no filesystem access.
pub(crate) struct BlobStore {
    /// Operational original-byte ceiling; independent of protocol validation.
    max_bytes: u64,
    /// Independent shared domain beneath the selected persistent state root.
    root: PathBuf,
    /// Incomplete connection-owned uploads; disconnect/timeout drops bytes.
    uploads: HashMap<BlobUploadId, Upload>,
    /// Bounded original readers holding shared cross-process coordination.
    reads: HashMap<BlobReadId, Reader>,
}

impl BlobStore {
    /// Constructs inert worker state; memory-only admission never constructs
    /// it.
    pub(crate) fn new(state_root: &Path) -> Self {
        Self {
            max_bytes: tau_proto::BlobLimits::default().stored_bytes.get(),
            root: state_root.join("blobs"),
            uploads: HashMap::new(),
            reads: HashMap::new(),
        }
    }

    /// Applies immutable harness policy before any transfer is admitted.
    pub(crate) fn set_max_bytes(&mut self, max_bytes: tau_proto::BlobSize) {
        self.max_bytes = max_bytes.get();
    }

    /// Drops abandoned connection state; committed objects and receipts
    /// survive.
    pub(crate) fn disconnect(&mut self, connection: &str) {
        self.uploads
            .retain(|_, upload| upload.connection != connection);
        self.reads.retain(|_, read| read.connection != connection);
    }

    /// Releases expired transfers even when no peer sends another request.
    pub(crate) fn expire(&mut self, now: Instant) {
        self.uploads.retain(|_, upload| upload.expires > now);
        self.reads.retain(|_, read| read.expires > now);
    }

    /// Executes one bounded RPC outside the harness loop.
    pub(crate) fn execute(
        &mut self,
        owner: &str,
        connection: &str,
        op: BlobOp,
        now: u64,
    ) -> Result<BlobValue, BlobError> {
        self.expire(Instant::now());
        match op {
            BlobOp::List { prefix, limit } => self.list(&prefix, limit, || true),
            BlobOp::Available => Ok(BlobValue::Done),
            BlobOp::Begin { size, identity } => self.begin(owner, connection, size, identity),
            BlobOp::Write {
                upload,
                offset,
                bytes,
            } => self.write(connection, &upload, offset, &bytes),
            BlobOp::Finalize { upload } => self.finalize(owner, connection, &upload, now),
            BlobOp::Abort { upload } => {
                if let Some(active) = self.uploads.get(&upload)
                    && active.connection != connection
                {
                    return Err(BlobError::Permission);
                }
                self.uploads.remove(&upload);
                // Once finalization has an intent, it may have committed. Abort
                // never removes an intent, receipt, or shared original.
                Ok(BlobValue::Done)
            }
            BlobOp::Stat { key } => {
                let _lock = self.lock(false)?;
                Ok(BlobValue::Descriptor(self.descriptor(&key)?))
            }
            BlobOp::Open {
                key,
                report_missing,
            } => self.open(connection, key).map_err(|error| match error {
                BlobError::NotFound if !report_missing => BlobError::Unavailable,
                other => other,
            }),
            BlobOp::Read {
                read,
                offset,
                length,
            } => self.read(connection, &read, offset, length),
            BlobOp::Close { read } => {
                if let Some(active) = self.reads.get(&read)
                    && active.connection != connection
                {
                    return Err(BlobError::Permission);
                }
                self.reads.remove(&read);
                Ok(BlobValue::Done)
            }
        }
    }

    /// Uses ordinary CAS upload semantics, including retention renewal. No root
    /// or permanent pin is created; partial transfers are always disconnected.
    pub(crate) fn put_original(
        &mut self,
        connection: &str,
        name: &str,
        mime: &str,
        bytes: &[u8],
        cancelled: &impl Fn() -> bool,
    ) -> Result<BlobDescriptor, BlobError> {
        let result = (|| {
            let now = crate::blob_worker::unix_now();
            let BlobValue::Upload { upload } = self.execute(
                connection,
                connection,
                BlobOp::Begin {
                    identity: tau_proto::BlobIdentity::metadata(
                        Some(name.to_owned()),
                        Some(mime.to_owned()),
                    )?,
                    size: tau_proto::BlobSize::new(bytes.len() as u64)
                        .map_err(|_| BlobError::Invalid)?,
                },
                now,
            )?
            else {
                return Err(BlobError::Io);
            };
            for (index, chunk) in bytes.chunks(tau_proto::BLOB_CHUNK_BYTES).enumerate() {
                if cancelled() {
                    return Err(BlobError::Unavailable);
                }
                self.execute(
                    connection,
                    connection,
                    BlobOp::Write {
                        upload: upload.clone(),
                        offset: (index * tau_proto::BLOB_CHUNK_BYTES) as u64,
                        bytes: chunk.to_vec(),
                    },
                    now,
                )?;
            }
            if cancelled() {
                return Err(BlobError::Unavailable);
            }
            match self.execute(connection, connection, BlobOp::Finalize { upload }, now)? {
                BlobValue::Descriptor(descriptor) => Ok(descriptor),
                _ => Err(BlobError::Io),
            }
        })();
        self.disconnect(connection);
        result
    }

    fn begin(
        &mut self,
        owner: &str,
        connection: &str,
        size: tau_proto::BlobSize,
        identity: tau_proto::BlobIdentity,
    ) -> Result<BlobValue, BlobError> {
        if size.get() > self.max_bytes || !identity.is_valid_for_upload() {
            return Err(BlobError::Invalid);
        }
        // Preserve the former eight-times-16-MiB concurrent allocation ceiling.
        // One explicitly configured larger original may run alone.
        if self
            .uploads
            .values()
            .map(|upload| upload.size.get())
            .sum::<u64>()
            + size.get()
            > 128 * 1024 * 1024
            && !self.uploads.is_empty()
        {
            return Err(BlobError::Busy);
        }
        if self.uploads.len() + self.reads.len() >= TRANSFER_LIMIT {
            return Err(BlobError::Busy);
        }
        let upload = BlobUploadId::parse(new_id())?;
        self.uploads.insert(
            upload.clone(),
            Upload {
                owner: owner.to_owned(),
                connection: connection.to_owned(),
                size,
                identity,
                bytes: Vec::new(),
                expires: Instant::now() + TRANSFER_LIFETIME,
            },
        );
        Ok(BlobValue::Upload { upload })
    }

    fn write(
        &mut self,
        connection: &str,
        id: &BlobUploadId,
        offset: u64,
        bytes: &[u8],
    ) -> Result<BlobValue, BlobError> {
        if bytes.len() > BLOB_CHUNK_BYTES {
            return Err(BlobError::Invalid);
        }
        let upload = self.uploads.get_mut(id).ok_or(BlobError::Unavailable)?;
        if upload.connection != connection {
            return Err(BlobError::Permission);
        }
        let end = offset
            .checked_add(bytes.len() as u64)
            .ok_or(BlobError::Invalid)?;
        if end > upload.size.get() || offset > upload.bytes.len() as u64 {
            return Err(BlobError::Invalid);
        }
        if offset == upload.bytes.len() as u64 {
            upload.bytes.extend_from_slice(bytes);
        } else if upload.bytes.get(offset as usize..end as usize) != Some(bytes) {
            return Err(BlobError::Integrity);
        }
        Ok(BlobValue::Written {
            next_offset: upload.bytes.len() as u64,
        })
    }

    fn finalize(
        &mut self,
        owner: &str,
        connection: &str,
        id: &BlobUploadId,
        now: u64,
    ) -> Result<BlobValue, BlobError> {
        let _lock = self.lock(true)?;
        let receipt_path = self.root.join("operations").join(id.as_str());
        let mut receipt = if receipt_path.exists() {
            let receipt: Receipt = read_json(&receipt_path.join("receipt.json"))?;
            if receipt.version != 1 || receipt.owner != owner {
                return Err(BlobError::Permission);
            }
            if now >= receipt.expires_at {
                return Err(BlobError::Unavailable);
            }
            receipt
        } else {
            let upload = self.uploads.get(id).ok_or(BlobError::Unavailable)?;
            if upload.connection != connection || upload.owner != owner {
                return Err(BlobError::Permission);
            }
            if upload.bytes.len() as u64 != upload.size.get() {
                return Err(BlobError::Invalid);
            }
            let receipt = Receipt {
                version: 1,
                owner: owner.to_owned(),
                descriptor: BlobDescriptor::from_bytes(&upload.bytes, upload.identity.clone())?,
                put_at: now,
                expires_at: now.saturating_add(RECEIPT_LIFETIME),
                complete: false,
            };
            let staging = tempfile::Builder::new()
                .prefix(".staging-")
                .tempdir_in(self.root.join("operations"))
                .map_err(io_error)?;
            fs::set_permissions(staging.path(), fs::Permissions::from_mode(0o700))
                .map_err(io_error)?;
            write_synced(&staging.path().join("data"), &upload.bytes)?;
            write_json(&staging.path().join("receipt.json"), &receipt)?;
            sync_dir(staging.path())?;
            fs::rename(staging.path(), &receipt_path).map_err(io_error)?;
            sync_dir(&self.root.join("operations"))?;
            receipt
        };
        // A previous rename may have succeeded while its directory sync failed.
        // Re-establish the intent boundary before any retry mutates shared age.
        sync_dir(&receipt_path)?;
        sync_dir(&self.root.join("operations"))?;
        if !receipt.complete {
            self.publish_receipt(&receipt_path, &receipt)?;
            receipt.complete = true;
            replace_json(&receipt_path.join("receipt.json"), &receipt)?;
        }
        // A response-lost retry also repairs a previous receipt-parent sync
        // error.
        sync_dir(&receipt_path)?;
        // Data removal is recovery housekeeping, never a precondition for
        // success.
        let _ = fs::remove_file(receipt_path.join("data"));
        self.uploads.remove(id);
        Ok(BlobValue::Descriptor(receipt.descriptor))
    }

    fn publish_receipt(&self, receipt_path: &Path, receipt: &Receipt) -> Result<(), BlobError> {
        let key = &receipt.descriptor.key;
        let objects = self.root.join("blake3");
        let data = read_bounded(&receipt_path.join("data"))?;
        verify(&receipt.descriptor, &data)?;
        // Full digests remain private physical locators, not public identities.
        // The exclusive store lock serializes this collision check and publish.
        let digest = StorageDigest::from_hash(receipt.descriptor.identity.digest(&data));
        match self.resolve_short_digest(key) {
            Ok(existing) if existing != digest => return Err(BlobError::Integrity),
            Ok(_) | Err(BlobError::Unavailable) => {}
            Err(error) => return Err(error),
        }
        let object = objects.join(digest.as_hex());
        if object.exists() {
            let old = self.metadata(key)?;
            if old.descriptor(key.clone())? != receipt.descriptor {
                return Err(BlobError::Integrity);
            }
            if read_bounded(&object.join("data"))? != data {
                return Err(BlobError::Integrity);
            }
            replace_json(
                &object.join("meta.json"),
                &Metadata {
                    version: Metadata::version(&receipt.descriptor.identity),
                    identity: receipt.descriptor.identity.clone(),
                    size: receipt.descriptor.size.get(),
                    last_put_at: old.last_put_at.max(receipt.put_at),
                },
            )?;
        } else {
            let staging = tempfile::Builder::new()
                .prefix(".staging-")
                .tempdir_in(&objects)
                .map_err(io_error)?;
            fs::set_permissions(staging.path(), fs::Permissions::from_mode(0o700))
                .map_err(io_error)?;
            let protected = self.root.join("transcript-objects").join(digest.as_hex());
            let last_put_at = if transcript_roots::path_present(&protected)? {
                transcript_roots::require_directory(&protected)?;
                if transcript_roots::read_regular(&protected.join("data"), BLOB_MAX_BYTES)? != data
                {
                    return Err(BlobError::Integrity);
                }
                fs::hard_link(protected.join("data"), staging.path().join("data"))
                    .map_err(io_error)?;
                self.metadata(key)?.last_put_at.max(receipt.put_at)
            } else {
                write_synced(&staging.path().join("data"), &data)?;
                receipt.put_at
            };
            write_json(
                &staging.path().join("meta.json"),
                &Metadata {
                    version: Metadata::version(&receipt.descriptor.identity),
                    identity: receipt.descriptor.identity.clone(),
                    size: receipt.descriptor.size.get(),
                    last_put_at,
                },
            )?;
            sync_dir(staging.path())?;
            fs::rename(staging.path(), &object).map_err(io_error)?;
            sync_dir(&objects)?;
        }
        self.renew_transcript_object(&receipt.descriptor, receipt.put_at)?;
        // Also repairs an earlier object rename whose parent sync failed before
        // this retry took the existing-object branch.
        sync_dir(&objects)
    }

    fn metadata(&self, key: &BlobKey) -> Result<Metadata, BlobError> {
        let digest = self.storage_digest(key)?;
        self.metadata_at_digest(&digest)
    }

    /// Reads metadata at a validated physical digest without scanning catalogs;
    /// public identities must resolve through `storage_digest` first.
    fn metadata_at_digest(&self, digest: &StorageDigest) -> Result<Metadata, BlobError> {
        let metadata: Metadata = read_json(&self.object_directory(digest)?.join("meta.json"))?;
        if !metadata.valid() {
            return Err(BlobError::Integrity);
        }
        Ok(metadata)
    }

    fn descriptor(&self, key: &BlobKey) -> Result<BlobDescriptor, BlobError> {
        self.metadata(key)?.descriptor(key.clone())
    }

    /// Reads and verifies an ordinary prepared blob while cleanup is excluded.
    pub(crate) fn verified_image_bytes(
        &self,
        descriptor: &BlobDescriptor,
    ) -> Result<Vec<u8>, BlobError> {
        let _lock = self.lock(false)?;
        self.verified_image_bytes_locked(descriptor)
    }

    /// Reads one bounded immutable object under the caller's cleanup exclusion.
    fn verified_image_bytes_locked(
        &self,
        descriptor: &BlobDescriptor,
    ) -> Result<Vec<u8>, BlobError> {
        let digest = self.storage_digest(&descriptor.key)?;
        if self
            .metadata_at_digest(&digest)?
            .descriptor(descriptor.key.clone())?
            != *descriptor
        {
            return Err(BlobError::Integrity);
        }
        let directory = self.object_directory(&digest)?;
        transcript_roots::require_directory(&directory)?;
        let bytes = transcript_roots::read_regular(&directory.join("data"), descriptor.size.get())?;
        verify(descriptor, &bytes)?;
        Ok(bytes)
    }

    fn open(&mut self, connection: &str, key: BlobKey) -> Result<BlobValue, BlobError> {
        if self.uploads.len() + self.reads.len() >= TRANSFER_LIMIT {
            return Err(BlobError::Busy);
        }
        let lock = self.lock(false)?;
        let digest = self.find_storage_digest(&key)?.ok_or(BlobError::NotFound)?;
        let descriptor = self.metadata_at_digest(&digest)?.descriptor(key)?;
        if descriptor.size.get() > self.max_bytes {
            return Err(BlobError::Invalid);
        }
        let data = File::open(self.object_directory(&digest)?.join("data")).map_err(io_error)?;
        if data.metadata().map_err(io_error)?.len() != descriptor.size.get() {
            return Err(BlobError::Integrity);
        }
        let read = BlobReadId::parse(new_id())?;
        self.reads.insert(
            read.clone(),
            Reader {
                connection: connection.to_owned(),
                data,
                _lock: lock,
                size: descriptor.size.get(),
                expires: Instant::now() + TRANSFER_LIFETIME,
            },
        );
        Ok(BlobValue::Opened { read, descriptor })
    }

    fn read(
        &mut self,
        connection: &str,
        id: &BlobReadId,
        offset: u64,
        length: u32,
    ) -> Result<BlobValue, BlobError> {
        if length as usize > BLOB_CHUNK_BYTES || length == 0 {
            return Err(BlobError::Invalid);
        }
        let read = self.reads.get_mut(id).ok_or(BlobError::Unavailable)?;
        if read.connection != connection {
            return Err(BlobError::Permission);
        }
        if offset > read.size {
            return Err(BlobError::Invalid);
        }
        let mut bytes = vec![0; (read.size - offset).min(u64::from(length)) as usize];
        read.data.seek(SeekFrom::Start(offset)).map_err(io_error)?;
        read.data.read_exact(&mut bytes).map_err(io_error)?;
        let eof = offset + bytes.len() as u64 == read.size;
        // Explicit Close preserves exact last-chunk retransmission after
        // response loss.
        Ok(BlobValue::Chunk { offset, bytes, eof })
    }

    fn lock(&self, exclusive: bool) -> Result<File, BlobError> {
        private_dir(&self.root)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(self.root.join(".lock"))
            .map_err(io_error)?;
        let locked = if exclusive {
            FileExt::try_lock_exclusive(&lock)
        } else {
            FileExt::try_lock_shared(&lock)
        };
        locked.map_err(|error| {
            if error.kind() == io::ErrorKind::WouldBlock {
                BlobError::Busy
            } else {
                io_error(error)
            }
        })?;
        for name in ["blake3", "operations", ".cleanup"] {
            private_dir(&self.root.join(name))?;
        }
        sync_dir(&self.root)?;
        // Sync the domain entry as well as every successful publication parent.
        sync_dir(self.root.parent().ok_or(BlobError::Io)?)?;
        Ok(lock)
    }
}
