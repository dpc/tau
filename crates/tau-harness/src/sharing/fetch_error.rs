//! Closed diagnostics for the private same-user fetch reply. Keep peer input,
//! blob identifiers, and filesystem paths out of displayable errors.

use std::fmt;

/// Only ReceiveBusy may cause the harness to retry the fetch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum FetchError {
    Unavailable = 2,
    ReceiveBusy = 3,
    NoPeers = 4,
    PeerConnection = 5,
    PeerAuth = 6,
    PeerConnectionTimeout = 7,
    Deadline = 8,
    LookupExchange = 9,
    LookupBusy = 10,
    LookupReply = 11,
    TransferRequest = 12,
    TransferBusy = 13,
    TransferMiss = 14,
    TransferReply = 15,
    TransferInterrupted = 16,
    SizeLimit = 17,
    CacheBusy = 18,
    CacheIntegrity = 19,
    CacheIo = 20,
    CacheRejected = 21,
    TaskFailed = 22,
}

impl FetchError {
    pub(super) fn from_status(status: u8) -> Self {
        use FetchError::*;
        match status {
            3 => ReceiveBusy,
            4 => NoPeers,
            5 => PeerConnection,
            6 => PeerAuth,
            7 => PeerConnectionTimeout,
            8 => Deadline,
            9 => LookupExchange,
            10 => LookupBusy,
            11 => LookupReply,
            12 => TransferRequest,
            13 => TransferBusy,
            14 => TransferMiss,
            15 => TransferReply,
            16 => TransferInterrupted,
            17 => SizeLimit,
            18 => CacheBusy,
            19 => CacheIntegrity,
            20 => CacheIo,
            21 => CacheRejected,
            22 => TaskFailed,
            // Older workers reply with 2. Unknown future statuses also
            // remain a failure, never a complete miss or a retry signal.
            _ => Unavailable,
        }
    }

    pub(super) fn cache(error: tau_proto::BlobError) -> Self {
        match error {
            tau_proto::BlobError::Busy => Self::CacheBusy,
            tau_proto::BlobError::Integrity => Self::CacheIntegrity,
            tau_proto::BlobError::Io => Self::CacheIo,
            _ => Self::CacheRejected,
        }
    }
}

impl fmt::Display for FetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use FetchError::*;
        f.write_str(match self {
            Unavailable => "sharing worker could not fetch the blob",
            ReceiveBusy => "sharing worker is at download capacity",
            NoPeers => "sharing lookup has no peers to query",
            PeerConnection => "sharing lookup could not connect to a peer",
            PeerAuth => "sharing lookup could not authenticate a peer",
            PeerConnectionTimeout => {
                "sharing lookup timed out connecting to or authenticating a peer"
            }
            Deadline => "sharing fetch reached its deadline",
            LookupExchange => "sharing lookup could not exchange a request with a peer",
            LookupBusy => "peer could not complete the sharing lookup (busy or local store error)",
            LookupReply => "peer returned an invalid or unsupported sharing lookup reply",
            TransferRequest => "could not send the blob transfer request to the peer",
            TransferBusy => "peer could not serve the blob transfer (busy or local store error)",
            TransferMiss => "peer no longer offered the blob after a positive lookup",
            TransferReply => "peer returned an invalid blob transfer reply",
            TransferInterrupted => "blob transfer ended before a complete reply arrived",
            SizeLimit => "peer offered a blob larger than the local size limit",
            CacheBusy => "could not cache the downloaded blob: local blob store is busy",
            CacheIntegrity => "could not cache the downloaded blob: integrity check failed",
            CacheIo => "could not cache the downloaded blob: local filesystem I/O failed",
            CacheRejected => "local blob store rejected the downloaded blob",
            TaskFailed => "sharing worker task failed while looking up or caching the blob",
        })
    }
}

impl std::error::Error for FetchError {}
