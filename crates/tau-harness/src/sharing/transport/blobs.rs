//! BlobGet: same fixed header as Locate, fresh request proof. Success is
//! HAVE, u16 BE identity CBOR length, identity, u64 BE size, payload, FIN.
use std::path::PathBuf;

use iroh::endpoint::SendStream;
use tau_proto::{BlobDescriptor, BlobKey, BlobSize};
use tokio::sync::oneshot;

use super::*;
use crate::blob_store::BlobStore;

pub(super) const KIND: u8 = 1;
const IDENTITY_LIMIT: usize = 4096;

pub(super) fn reference(key: &BlobKey) -> Reference {
    Reference {
        kind: KIND,
        secret: blake3::derive_key("tau/share/2/blob", key.as_str().as_bytes()),
    }
}

/// One local CAS, never a forwarded namespace. Separate send/receive slots
/// bound private snapshots without deadlocking reciprocal fetches.
pub(in crate::sharing) struct Catalog {
    /// Participating state directory.
    pub(super) root: PathBuf,
    /// Worker-wide storage policy.
    limit: BlobSize,
    /// Bounded blocking scans.
    scans: Arc<Semaphore>,
    /// In-flight snapshots, charged through the last write.
    sends: Arc<Semaphore>,
    /// In-flight private copies, charged through publication.
    receives: Arc<Semaphore>,
}

impl Catalog {
    pub(in crate::sharing) fn new(root: PathBuf, limit: BlobSize) -> Arc<Self> {
        Arc::new(Self {
            root,
            limit,
            scans: Arc::new(Semaphore::new(4)),
            sends: Arc::new(Semaphore::new(2)),
            receives: Arc::new(Semaphore::new(2)),
        })
    }

    fn store(&self) -> BlobStore {
        let mut store = BlobStore::new(&self.root);
        store.set_max_bytes(self.limit);
        store
    }

    pub(super) async fn answer(
        self: Arc<Self>,
        query: Query,
        method: u16,
        proof: &[u8],
        tx: &mut SendStream,
    ) -> Result<()> {
        let stream = tx.id().index();
        let proof: [u8; 32] = proof.try_into().map_err(|_| ())?;
        let snapshot = method == GET;
        let resolved = tokio::task::spawn_blocking(move || {
            let _scan = self.scans.clone().try_acquire_owned().map_err(|_| ())?;
            let slot = snapshot
                .then(|| self.sends.clone().try_acquire_owned())
                .transpose()
                .map_err(|_| ())?;
            let found = self
                .store()
                .probe(
                    |key| {
                        let r = reference(key);
                        let expected = if snapshot {
                            query.request(&r.secret, method, stream)
                        } else {
                            query.tag(&r.secret, 0)
                        };
                        verify(expected, &proof).is_ok()
                    },
                    snapshot,
                )
                .map_err(|_| ())?;
            Ok::<_, ()>((query, found, slot))
        })
        .await
        .map_err(|_| ())?;
        let Ok((query, found, _slot)) = resolved else {
            return tx.write_all(&[BUSY]).await.map_err(|_| ());
        };
        let Some((descriptor, bytes)) = found else {
            return tx.write_all(&[MISS]).await.map_err(|_| ());
        };
        let mut header = vec![HAVE];
        if snapshot {
            let identity =
                tau_proto::encode_message_to_vec(&descriptor.identity).map_err(|_| ())?;
            if identity.len() > IDENTITY_LIMIT {
                return Err(());
            }
            header.extend((identity.len() as u16).to_be_bytes());
            header.extend(identity);
            header.extend(descriptor.size.get().to_be_bytes());
        } else {
            header.extend(query.tag(&reference(&descriptor.key).secret, 1).as_bytes());
        }
        tx.write_all(&header).await.map_err(|_| ())?;
        if snapshot {
            tx.write_all(&bytes).await.map_err(|_| ())?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) async fn assert_receive_backpressure(
        self: &Arc<Self>,
        fleet: Arc<Fleet>,
        key: BlobKey,
    ) {
        let _held = self
            .receives
            .try_acquire_many(2)
            .expect("all receive slots");
        assert_eq!(
            self.clone().fetch(fleet, key).await,
            Err(FetchError::ReceiveBusy)
        );
    }

    /// A dropped future withdraws publication authority up to the commit cut.
    pub(in crate::sharing) async fn fetch(
        self: Arc<Self>,
        fleet: Arc<Fleet>,
        key: BlobKey,
    ) -> std::result::Result<bool, FetchError> {
        let slot = self
            .receives
            .clone()
            .try_acquire_owned()
            .map_err(|_| FetchError::ReceiveBusy)?;
        // Even a local publication conflict hereafter would retry a full
        // download.
        self.download(fleet, key, slot).await
    }

    async fn download(
        self: Arc<Self>,
        fleet: Arc<Fleet>,
        key: BlobKey,
        slot: tokio::sync::OwnedSemaphorePermit,
    ) -> std::result::Result<bool, FetchError> {
        let r = reference(&key);
        let Some((link, query)) = fleet.locate(r).await? else {
            return Ok(false);
        };
        let (mut tx, mut rx) = link
            .open_bi()
            .await
            .map_err(|()| FetchError::TransferRequest)?;
        let mut header = GET.to_be_bytes().to_vec();
        header.push(KIND);
        header.extend(query.nonce);
        header.extend(query.request(&r.secret, GET, tx.id().index()).as_bytes());
        tx.write_all(&header)
            .await
            .map_err(|_| FetchError::TransferRequest)?;
        tx.finish().map_err(|_| FetchError::TransferRequest)?;

        // Negative GET replies carry only the status byte, not a prelude.
        let mut status = [0; 1];
        rx.read_exact(&mut status)
            .await
            .map_err(|_| FetchError::TransferInterrupted)?;
        match status[0] {
            HAVE => {}
            BUSY => return Err(FetchError::TransferBusy),
            MISS => return Err(FetchError::TransferMiss),
            _ => return Err(FetchError::TransferReply),
        }
        let mut len = [0; 2];
        rx.read_exact(&mut len)
            .await
            .map_err(|_| FetchError::TransferInterrupted)?;
        let len = u16::from_be_bytes(len) as usize;
        if IDENTITY_LIMIT < len {
            return Err(FetchError::TransferReply);
        }
        let mut identity_bytes = vec![0; len];
        rx.read_exact(&mut identity_bytes)
            .await
            .map_err(|_| FetchError::TransferInterrupted)?;
        let identity = tau_proto::decode_message_from_slice(&identity_bytes)
            .map_err(|_| FetchError::TransferReply)?;
        let mut size = [0; 8];
        rx.read_exact(&mut size)
            .await
            .map_err(|_| FetchError::TransferInterrupted)?;
        let size = BlobSize::new(u64::from_be_bytes(size)).map_err(|_| FetchError::SizeLimit)?;
        if size.get() > self.limit.get() {
            return Err(FetchError::SizeLimit);
        }
        let descriptor = BlobDescriptor {
            key,
            size,
            identity,
        };
        let mut bytes = vec![0; size.get() as usize];
        rx.read_exact(&mut bytes)
            .await
            .map_err(|_| FetchError::TransferInterrupted)?;
        rx.read_to_end(0).await.map_err(|error| match error {
            ReadToEndError::TooLong => FetchError::TransferReply,
            _ => FetchError::TransferInterrupted,
        })?;
        let (revoked, _live) = oneshot::channel::<()>();
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            self.store()
                .ingest(&descriptor, &bytes, || !revoked.is_closed())
        })
        .await
        .map_err(|_| FetchError::TaskFailed)?
        .map_err(FetchError::cache)?;
        Ok(true)
    }
}
