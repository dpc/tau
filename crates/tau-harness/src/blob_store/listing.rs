//! Advisory bounded-memory discovery on the sole blob filesystem worker.

use tau_proto::{BLOB_LIST_LIMIT, BlobListEntry, blob_prefix_valid};

use super::*;

/// Total scan decision budget, checked between filesystem operations.
const SCAN_BUDGET: Duration = Duration::from_secs(2);

impl BlobStore {
    /// Returns a complete top-N answer or an error, never a misleading partial
    /// page.
    ///
    /// This advisory scan intentionally holds no retention lock. Atomic
    /// metadata replacement makes individual observations coherent; puts
    /// and cleanup may race the overall page. Filesystem syscalls
    /// themselves are not interruptible.
    pub(crate) fn list(
        &self,
        prefix: &str,
        limit: u8,
        alive: impl Fn() -> bool,
    ) -> Result<BlobValue, BlobError> {
        if self.forwarded.is_some() {
            return Err(BlobError::Permission);
        }
        if !blob_prefix_valid(prefix) || limit == 0 || BLOB_LIST_LIMIT < limit {
            return Err(BlobError::Invalid);
        }
        let started = Instant::now();
        let check = || {
            if !alive() || started.elapsed() >= SCAN_BUDGET {
                Err(BlobError::Busy)
            } else {
                Ok(())
            }
        };
        check()?;
        let directory = match fs::read_dir(self.root.join("blake3")) {
            Ok(directory) => directory,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(BlobValue::Listed { entries: vec![] });
            }
            Err(error) => return Err(io_error(error)),
        };
        let mut entries: Vec<BlobListEntry> = Vec::with_capacity(limit as usize + 1);
        for entry in directory {
            check()?;
            let entry = entry.map_err(io_error)?;
            if !entry.file_type().map_err(io_error)?.is_dir() {
                continue;
            }
            let name = entry.file_name();
            let Ok(digest) = StorageDigest::parse(&name.to_string_lossy()) else {
                continue;
            };
            let key = digest.key();
            if !key.as_str().starts_with(prefix) {
                continue;
            }
            let metadata = match self.metadata_at_digest(&digest) {
                Ok(metadata) => metadata,
                Err(BlobError::Unavailable | BlobError::Integrity) => continue,
                Err(error) => return Err(error),
            };
            entries.push(BlobListEntry {
                descriptor: metadata.descriptor(key)?,
                last_put_at: metadata.last_put_at,
            });
            entries.sort_unstable_by(|a, b| {
                b.last_put_at
                    .cmp(&a.last_put_at)
                    .then_with(|| a.descriptor.key.as_str().cmp(b.descriptor.key.as_str()))
            });
            entries.truncate(limit as usize);
        }
        for entry in &entries {
            check()?;
            // Resolve only the bounded selected page. Ambiguous identities
            // invalidate it without rescanning the store for every candidate.
            self.storage_digest(&entry.descriptor.key)?;
        }
        check()?;
        Ok(BlobValue::Listed { entries })
    }
}
