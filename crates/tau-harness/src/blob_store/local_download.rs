use std::path::Path;

use tau_client::BlobDownload;
use tau_proto::{BLOB_MAX_BYTES, BlobDescriptor, BlobError, BlobKey, BlobSize};

use super::BlobStore;

/// Reads and verifies one known original from a local persistent state root.
///
/// This offline read uses the protocol object ceiling rather than any running
/// session's upload policy. It never forwards requests or renews blob age.
pub fn download_local_blob(
    state_root: &Path,
    key: BlobKey,
) -> Result<(BlobDescriptor, Vec<u8>), BlobError> {
    const CONNECTION: &str = "local-download";
    let max_bytes = BlobSize::new(BLOB_MAX_BYTES)?;
    let mut store = BlobStore::new(state_root);
    store.set_max_bytes(max_bytes);
    let mut download = BlobDownload::with_max_bytes(key, max_bytes);
    while let Some(op) = download.next_op() {
        download.accept(store.execute(CONNECTION, CONNECTION, op, 0)?)?;
    }
    let descriptor = download.descriptor().cloned().ok_or(BlobError::Integrity)?;
    Ok((descriptor, download.into_bytes()?))
}
