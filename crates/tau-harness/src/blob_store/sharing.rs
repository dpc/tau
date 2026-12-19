//! Local-only sharing boundary. Neither side holds a CAS lock over IPC or WAN.
use super::*;

impl BlobStore {
    /// Preserve the distinction between a complete local miss and an error
    /// before the public Open/Stat error mapping.
    pub(crate) fn lookup(
        &mut self,
        connection: &str,
        key: BlobKey,
        open: bool,
    ) -> Result<BlobValue, BlobError> {
        if open {
            return self.open(connection, key);
        }
        let _lock = self.lock(false)?;
        let digest = self.find_storage_digest(&key)?.ok_or(BlobError::NotFound)?;
        Ok(BlobValue::Descriptor(
            self.metadata_at_digest(&digest)?.descriptor(key)?,
        ))
    }

    /// Resolve exactly one tag. Only a second, stream-bound proof can
    /// request a snapshot; validate the full physical digest before serving.
    pub(crate) fn probe(
        &self,
        matches: impl Fn(&BlobKey) -> bool,
        snapshot: bool,
    ) -> Result<Option<(BlobDescriptor, Vec<u8>)>, BlobError> {
        let _lock = self.lock(false)?;
        self.probe_snapshot(matches, snapshot)
    }

    /// Caller holds the CAS lock or owns a quiescent offline snapshot.
    pub(super) fn probe_snapshot(
        &self,
        matches: impl Fn(&BlobKey) -> bool,
        snapshot: bool,
    ) -> Result<Option<(BlobDescriptor, Vec<u8>)>, BlobError> {
        let Some(digest) =
            self.scan_digest(|name| BlobKey::from_digest(name).is_ok_and(|k| matches(&k)))?
        else {
            return Ok(None);
        };
        let descriptor = self.metadata_at_digest(&digest)?.descriptor(digest.key())?;
        if descriptor.size.get() > self.max_bytes {
            return Err(BlobError::Invalid);
        }
        let mut bytes = Vec::new();
        if snapshot {
            let directory = self.object_directory(&digest)?;
            transcript_roots::require_directory(&directory)?;
            bytes = transcript_roots::read_regular(&directory.join("data"), descriptor.size.get())?;
            if bytes.len() as u64 != descriptor.size.get()
                || StorageDigest::from_hash(descriptor.identity.digest(&bytes)) != digest
            {
                return Err(BlobError::Integrity);
            }
        }
        Ok(Some((descriptor, bytes)))
    }

    /// Publish an ordinary copy without converting historical identities or
    /// renewing an object that arrived concurrently.
    pub(crate) fn ingest(
        &self,
        descriptor: &BlobDescriptor,
        bytes: &[u8],
        alive: impl Fn() -> bool,
    ) -> Result<(), BlobError> {
        if !descriptor.identity.is_bounded()
            || descriptor.size.get() > self.max_bytes
            || bytes.len() as u64 != descriptor.size.get()
        {
            return Err(BlobError::Invalid);
        }
        let digest = StorageDigest::from_hash(descriptor.identity.digest(bytes));
        if digest.key() != descriptor.key {
            return Err(BlobError::Integrity);
        }
        let (_lock, exclusive) = match self.lock(true) {
            Ok(lock) => (lock, true),
            // A reader can already hold the new copy. Verification needs
            // only a shared lock and must not renew its age.
            Err(BlobError::Busy) => (self.lock(false)?, false),
            Err(error) => return Err(error),
        };
        if let Some(existing) = self.find_storage_digest(&descriptor.key)? {
            return self.verify_existing_locked(&existing, &digest, descriptor, bytes);
        }
        if !exclusive {
            return Err(BlobError::Busy);
        }
        if !alive() {
            return Err(BlobError::Unavailable);
        }
        self.publish_original(
            &digest,
            descriptor,
            bytes,
            crate::blob_worker::unix_now(),
            alive,
        )
    }

    fn verify_existing_locked(
        &self,
        existing: &StorageDigest,
        digest: &StorageDigest,
        descriptor: &BlobDescriptor,
        bytes: &[u8],
    ) -> Result<(), BlobError> {
        if existing != digest || self.verified_image_bytes_locked(descriptor)? != bytes {
            return Err(BlobError::Integrity);
        }
        Ok(())
    }
}
