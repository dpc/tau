//! Opportunistic, cross-process-coordinated blob retention and recovery.

use super::*;

#[cfg(test)]
mod tests;

/// Bound work in a single startup maintenance pass.
const CLEANUP_LIMIT: usize = 1024;

/// Historical v1 operation record, read only to validate expiry cleanup.
#[derive(serde::Deserialize)]
struct LegacyReceipt {
    /// Closed schema version.
    version: u32,
    /// Original expiry, independent of blob retention.
    expires_at: u64,
    /// Historical configured instance/session owner.
    #[serde(rename = "owner")]
    _owner: String,
    /// Historical immutable object metadata.
    #[serde(rename = "descriptor")]
    _descriptor: BlobDescriptor,
    /// Historical fixed publication timestamp.
    #[serde(rename = "put_at")]
    _put_at: u64,
    /// Whether original publication was recorded as complete.
    #[serde(rename = "complete")]
    _complete: bool,
}

/// Path-free summary shared by the startup log and harness notice.
#[derive(Debug, Default)]
pub(crate) struct BlobCleanupReport {
    /// Malformed receipts preserved during operation cleanup.
    receipts: usize,
    /// Malformed object records preserved during the candidate scan.
    objects: usize,
    /// A non-contention failure prevented an authoritative transcript root
    /// scan.
    root_scan_failed: bool,
    /// First fail-fast error, distinct from a completed pass with skips.
    stopped: Option<BlobError>,
}

impl BlobCleanupReport {
    /// Whether bookkeeping problems merit a nonfatal harness notice.
    pub(crate) fn has_findings(&self) -> bool {
        self.receipts != 0 || self.objects != 0 || self.root_scan_failed
    }

    /// Preserve the first terminal error, or Integrity for a completed scan
    /// with skips.
    pub(crate) fn result(&self) -> Result<(), BlobError> {
        if let Some(error) = self.stopped {
            Err(error)
        } else if self.has_findings() {
            Err(BlobError::Integrity)
        } else {
            Ok(())
        }
    }
}

impl std::fmt::Display for BlobCleanupReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("shared blob cleanup ")?;
        if self.root_scan_failed {
            f.write_str("stopped before object deletion: transcript retention metadata could not be verified")?;
        } else if self.stopped.is_some() {
            f.write_str("did not complete")?;
        } else {
            f.write_str("completed with preserved entries")?;
        }
        if self.receipts != 0 {
            write!(f, "; skipped transfer bookkeeping: {}", self.receipts)?;
        }
        if self.objects != 0 {
            write!(f, "; skipped object metadata: {}", self.objects)?;
        }
        Ok(())
    }
}

impl BlobStore {
    /// Runs a bounded opportunistic cleanup pass; busy readers skip this pass.
    ///
    /// Call only in persistent mode. Missing roots remain untouched. Unknown or
    /// malformed entries are preserved and counted as failures.
    #[cfg(test)]
    pub(crate) fn cleanup(&self, retention: Option<Duration>, now: u64) -> Result<(), BlobError> {
        self.cleanup_reporting(retention, now).result()
    }

    /// Runs cleanup and records its outcome without carrying private storage
    /// paths.
    pub(crate) fn cleanup_reporting(
        &self,
        retention: Option<Duration>,
        now: u64,
    ) -> BlobCleanupReport {
        let mut report = BlobCleanupReport::default();
        report.stopped = self.cleanup_pass(retention, now, &mut report).err();
        report
    }

    fn cleanup_pass(
        &self,
        retention: Option<Duration>,
        now: u64,
        report: &mut BlobCleanupReport,
    ) -> Result<(), BlobError> {
        if !self.root.exists() {
            return Ok(());
        }
        let _lock = self.lock(true)?;
        let legacy_operations = self.recover_detaches(report, sync_dir)?;
        // Respect the expiry of pre-existing private finalization data. Live
        // upload handling never reads or creates this directory.
        for entry in legacy_operations.into_iter().flatten().take(CLEANUP_LIMIT) {
            let entry = entry.map_err(io_error)?;
            if !entry.file_type().map_err(io_error)?.is_dir() {
                continue;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(".staging-") {
                self.detach(&entry.path())?;
            } else if blob_identifier(&name) {
                let receipt_path = entry.path().join("receipt.json");
                let receipt = match read_json::<LegacyReceipt>(&receipt_path) {
                    Ok(receipt) if receipt.version == 1 => receipt,
                    Ok(_) | Err(BlobError::Integrity) => {
                        report.receipts += 1;
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                if now >= receipt.expires_at {
                    self.detach(&entry.path())?;
                }
            }
        }
        let mut entries = fs::read_dir(self.root.join("blake3"))
            .map_err(io_error)?
            .take(CLEANUP_LIMIT)
            .collect::<Result<Vec<_>, _>>()
            .map_err(io_error)?;
        match fs::read_dir(self.root.join("transcript-objects")) {
            Ok(protected) => entries.extend(
                protected
                    .take(CLEANUP_LIMIT)
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(io_error)?,
            ),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_error(error)),
        }
        let candidates = entries
            .iter()
            .filter_map(|entry| {
                StorageDigest::parse(&entry.file_name().to_string_lossy())
                    .ok()
                    .map(|digest| digest.key())
            })
            .collect();
        // Never detach from a partial root scan. This includes malformed or
        // missing manifests and exhausted scan budgets.
        let retained = self
            .retained_transcript_blobs(&candidates)
            .inspect_err(|error| {
                report.root_scan_failed = *error != BlobError::Busy;
            })?;
        for entry in entries {
            if !entry.file_type().map_err(io_error)?.is_dir() {
                continue;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(".staging-") {
                self.detach(&entry.path())?;
                continue;
            }
            let Ok(digest) = StorageDigest::parse(&name) else {
                continue;
            };
            let key = digest.key();
            if retained.contains(&key) {
                continue;
            }
            // An ordinary object and its protected alias have separate records.
            let directory = entry.path();
            let metadata = match Metadata::read(&directory, Access::Exclusive) {
                Ok(metadata) => metadata,
                Err(BlobError::Integrity) => {
                    report.objects += 1;
                    continue;
                }
                Err(error) => return Err(error),
            };
            if retention.is_some_and(|age| {
                now.checked_sub(metadata.last_put_at)
                    .is_some_and(|elapsed| elapsed >= age.as_secs())
            }) {
                // Age was read under the same stable exclusive lock as renewal
                // and detach, not from a stale enumeration-time observation.
                self.detach(&directory)?;
            }
        }
        Ok(())
    }

    /// Finish interrupted detaches under the exclusive lock, returning the
    /// legacy directory iterator for receipt cleanup.
    fn recover_detaches(
        &self,
        report: &mut BlobCleanupReport,
        mut sync: impl FnMut(&Path) -> Result<(), BlobError>,
    ) -> Result<Option<fs::ReadDir>, BlobError> {
        let cleanup = self.root.join(".cleanup");
        let operations = self.root.join("operations");
        let legacy_operations = match fs::read_dir(&operations) {
            Ok(entries) => {
                sync(&operations)?;
                Some(entries)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(io_error(error)),
        };
        sync(&self.root.join("blake3"))?;
        // Staging doesn't identify the source. Even with empty staging, make
        // any visible owner release durable before scanning candidates.
        let mut sync_optional = |name: &str| {
            let path = self.root.join(name);
            if transcript_roots::path_present(&path)? {
                transcript_roots::require_directory(&path)?;
                sync(&path)?;
            }
            Ok(())
        };
        sync_optional("transcript-objects")?;
        sync_optional("transcript-roots").inspect_err(|error| {
            report.root_scan_failed = *error != BlobError::Busy;
        })?;
        sync(&cleanup)?;
        for entry in fs::read_dir(&cleanup)
            .map_err(io_error)?
            .take(CLEANUP_LIMIT)
        {
            let entry = entry.map_err(io_error)?;
            if entry.file_type().map_err(io_error)?.is_dir()
                && blob_identifier(&entry.file_name().to_string_lossy())
            {
                fs::remove_dir_all(entry.path()).map_err(io_error)?;
                sync(&cleanup)?;
            }
        }
        Ok(legacy_operations)
    }

    pub(super) fn detach(&self, path: &Path) -> Result<(), BlobError> {
        let cleanup = self.root.join(".cleanup");
        let detached = cleanup.join(new_id());
        fs::rename(path, &detached).map_err(io_error)?;
        sync_dir(path.parent().ok_or(BlobError::Io)?)?;
        sync_dir(&cleanup)?;
        fs::remove_dir_all(detached).map_err(io_error)?;
        sync_dir(&cleanup)
    }
}
