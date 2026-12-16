//! Private named services and live bearer sockets. Endpoint numbers belong to
//! the sending connection and must never be reused. Registration, attachment
//! and offer numbers belong to the broker; none confer authority alone.
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::{ExtensionName, ProtocolVersion};

/// Maximum binary chunk and initial independent single-frame window.
pub const CHUNK: usize = 8192;
/// Maximum bytes of non-secret service metadata.
pub const DESCRIPTOR: usize = 4096;
/// Maximum wait for the publisher to accept an offer.
pub const SETUP: Duration = Duration::from_secs(10);

/// Require support advertised by the opposite endpoint.
pub fn supported(version: Option<ProtocolVersion>) -> bool {
    version.is_some_and(|v| v.major == 29 && v.minor >= 32)
}

/// Optional capability operations require explicit support at both ends.
pub fn capabilities_supported(version: Option<ProtocolVersion>) -> bool {
    version.is_some_and(|v| v.major == 29 && v.minor >= 57)
}

/// Opaque 256-bit bearer. Only its canonical text form is shareable.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capability(pub [u8; 32]);

impl Capability {
    /// Parse an exact lowercase socket reference, never a bare key or URI
    /// alias.
    pub fn parse(text: &str) -> Option<Self> {
        let key = text.strip_prefix("tau-socket:")?;
        if !key
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return None;
        }
        Some(Self(*blake3::Hash::from_hex(key).ok()?.as_bytes()))
    }
    /// Explicitly disclose the full bearer.
    pub fn reference(self) -> String {
        format!("tau-socket:{}", blake3::Hash::from_bytes(self.0).to_hex())
    }
}

impl std::fmt::Debug for Capability {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<private socket capability>")
    }
}

/// A current match for one exact selector.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registration {
    /// Unique within this live broker.
    pub id: u64,
    /// Publisher-defined, public metadata.
    #[serde(with = "serde_bytes")]
    pub descriptor: Vec<u8>,
}

/// One ordered transition on a single watch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Change {
    /// Always the first observation, including when no listener exists.
    Snapshot(Option<Registration>),
    /// A fresh generation has begun.
    Available(Registration),
    /// This generation and its children have ended.
    Withdrawn(u64),
}

/// One direction of an established byte stream.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Frame {
    /// Nonempty bytes spending the sole outstanding send credit.
    Data(#[serde(with = "serde_bytes")] Vec<u8>),
    /// Restore one credit after fully consuming the chunk.
    Consumed,
    /// Finish sending after all queued bytes.
    Fin,
}

/// Private command correlated by a connection-local endpoint.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    /// Fresh on setup; stable until close.
    pub endpoint: u64,
    /// Operation on this endpoint.
    pub op: Op,
}

/// Operations sent only after the sender's own Ready.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Op {
    /// Probe for operational activation on reserved endpoint zero.
    Activate,
    /// Export a service as the authenticated configured instance.
    Listen {
        name: String,
        #[serde(with = "serde_bytes")]
        descriptor: Vec<u8>,
    },
    /// Subscribe to exactly one service.
    Watch {
        publisher: ExtensionName,
        name: String,
    },
    /// Attach through an existing watch on this connection.
    Attach { watch: u64, registration: u64 },
    /// Create a stream through an owned attachment.
    Open { attachment: u64 },
    /// Accept an outstanding offer into a new local endpoint.
    Accept { offer: u64 },
    /// Advance a confirmed stream.
    Stream(Frame),
    /// Cancel this endpoint and descendants.
    Close,
    /// Revoke all endpoints after local socket lane failure.
    CloseAll,
    /// Publish an unnamed live listener, receiving a fresh bearer.
    ListenCapability,
    /// Attach by exact bearer without dialing a target.
    AttachCapability(Capability),
    /// Refuse a pending offer on this capability listener.
    Reject { offer: u64 },
}

/// Private response delivered only to the owning connection.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Delivery {
    /// Local endpoint originally chosen by the recipient.
    pub endpoint: u64,
    /// Transition on this endpoint.
    pub notice: Notice,
}

/// Ordered broker notifications.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Notice {
    /// The connection has cleared the startup barrier.
    Active,
    /// Setup committed; includes the registration, attachment or stream ID.
    Ready(u64),
    /// Initial watch confirmation or subsequent change.
    Discovery(Change),
    /// New stream awaiting acceptance on a listener.
    Offer(u64),
    /// Pending offer canceled or expired.
    Canceled(u64),
    /// Confirmed stream traffic.
    Stream(Frame),
    /// Terminal rejection or reset.
    Closed(Failure),
    /// Registration committed; the local endpoint, not the bearer, owns it.
    Published(Capability),
    /// Shared stream ready; wait for a separate end-to-end drain result.
    SharedStream(u64),
    /// Both FINs committed locally. True confirms receipt by the peer broker.
    /// False preserves final inbound bytes but leaves outbound delivery
    /// uncertain.
    Drained(bool),
}

/// Content-free reason for an unsuccessful operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Failure {
    Invalid,
    Duplicate,
    Limit,
    Stale,
    Timeout,
    Reset,
    /// Missing sharing lease or exact instance permission.
    Denied,
}

impl std::fmt::Debug for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<private socket frame>")
    }
}

impl std::fmt::Debug for Delivery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<private socket frame>")
    }
}
