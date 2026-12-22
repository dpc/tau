//! Transport-agnostic connection abstractions used by the [`crate::bus`].
//!
//! Stdio, Unix socket, and in-memory test clients all plug into the same
//! routing layer through the [`ConnectionSink`] trait.

use std::borrow::Cow;
use std::error::Error;
use std::fmt;

use serde::{Deserialize, Serialize};
use tau_proto::{ClientKind, ConnectionId, ExtensionName, HarnessOutputMessage};

/// The origin class of one live connection.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionOrigin {
    Supervised,
    Socket,
    InMemory,
}

/// Metadata describing one live connection.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ConnectionMetadata {
    /// Allocated route identity for this live connection.
    pub id: ConnectionId,
    /// Canonical protocol client name.
    pub name: ExtensionName,
    /// Protocol client kind.
    pub kind: ClientKind,
    /// Transport origin.
    pub origin: ConnectionOrigin,
}

/// Metadata supplied before a connection receives its live route identity.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PendingConnectionMetadata {
    /// Requested identity, or `None` when the bus must allocate one.
    pub id: Option<ConnectionId>,
    /// Canonical protocol client name.
    pub name: ExtensionName,
    /// Protocol client kind.
    pub kind: ClientKind,
    /// Transport origin.
    pub origin: ConnectionOrigin,
}

/// One harness output message routed through the internal bus.
#[derive(Clone, Debug, PartialEq)]
pub struct RoutedFrame {
    /// Publishing live connection, or `None` for an internal source.
    pub source_id: Option<ConnectionId>,
    /// Output frame to route.
    pub frame: HarnessOutputMessage,
    /// Exact execution connection captured at publication, never sent on the
    /// wire.
    tool_start_owner: Option<ConnectionId>,
}

impl RoutedFrame {
    /// Creates a routed output message with an optional source connection.
    #[must_use]
    pub fn new(source_id: Option<ConnectionId>, frame: HarnessOutputMessage) -> Self {
        Self {
            source_id,
            frame,
            tool_start_owner: None,
        }
    }

    /// Broadcast a live tool start as observation-only except for its routed
    /// executor. Internal tools have no extension executor.
    #[must_use]
    pub fn with_tool_start_owner(mut self, owner: Option<ConnectionId>) -> Self {
        if let HarnessOutputMessage::Deliver(delivery) = &mut self.frame
            && delivery.executable_tool_start().is_some()
        {
            delivery.tool_start_observer = true;
            self.tool_start_owner = owner;
        }
        self
    }

    /// Project one shared publication at egress without retaining a second
    /// event in the stream. Only the selected executor needs a private copy.
    #[must_use]
    pub fn for_recipient(&self, recipient: &ConnectionId) -> Cow<'_, Self> {
        if self.tool_start_owner.as_ref() != Some(recipient) {
            return Cow::Borrowed(self);
        }
        let mut routed = self.clone();
        if let HarnessOutputMessage::Deliver(delivery) = &mut routed.frame {
            delivery.tool_start_observer = false;
        }
        Cow::Owned(routed)
    }
}

/// Process-local identity of one shared connection egress stream.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct SharedDeliveryGroup(
    /// Owner-allocated value meaningful only inside the current process.
    u64,
);

impl SharedDeliveryGroup {
    /// Creates a stream identity from an owner-allocated process-local value.
    #[must_use]
    pub fn new(value: u64) -> Self {
        Self(value)
    }
}

/// Process-local identity of one consumer generation in a shared stream.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct SharedConsumerId(
    /// Owner-allocated generation value meaningful only inside its stream.
    u64,
);

impl SharedConsumerId {
    /// Creates a consumer identity from an owner-allocated process-local value.
    #[must_use]
    pub fn new(value: u64) -> Self {
        Self(value)
    }
}

/// Opaque process-local destination in a shared connection egress stream.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct SharedDeliveryTarget {
    /// Identifies the shared stream that owns this destination.
    group: SharedDeliveryGroup,
    /// Identifies one consumer generation within the shared stream.
    consumer: SharedConsumerId,
}

impl SharedDeliveryTarget {
    /// Creates one immutable target from semantic stream and generation IDs.
    #[must_use]
    pub fn new(group: SharedDeliveryGroup, consumer: SharedConsumerId) -> Self {
        Self { group, consumer }
    }

    /// Returns the shared stream identity.
    #[must_use]
    pub fn group(self) -> SharedDeliveryGroup {
        self.group
    }

    /// Returns the consumer generation identity.
    #[must_use]
    pub fn consumer(self) -> SharedConsumerId {
        self.consumer
    }
}

/// A sink that accepts routed frames for one live connection.
pub trait ConnectionSink {
    /// Sends one frame through the sink's direct per-connection path.
    ///
    /// In-process adapters can implement only this method. Harness transport
    /// sinks additionally expose a shared-stream target so the bus can admit
    /// one retained frame for every eligible connection generation.
    fn send(&mut self, frame: RoutedFrame) -> Result<(), ConnectionSendError>;

    /// Returns the sink's immutable shared-stream destination, when supported.
    fn shared_delivery_target(&self) -> Option<SharedDeliveryTarget> {
        None
    }

    /// Admits one frame once for all named destinations in this sink's stream.
    fn send_shared(
        &mut self,
        frame: RoutedFrame,
        targets: &[SharedDeliveryTarget],
    ) -> Result<Vec<SharedDeliveryTarget>, ConnectionSendError> {
        debug_assert_eq!(targets.len(), 1);
        self.send(frame)?;
        Ok(targets.to_vec())
    }

    /// Pauses follower output while replay establishes its live-tail barrier.
    fn begin_catch_up(&mut self) {}

    /// Releases follower output after replay and its completion boundary.
    fn finish_catch_up(&mut self) {}

    /// Retires this exact consumer generation without draining retained output.
    fn retire(&mut self) {}
}

/// A per-connection visibility hook.
pub trait VisibilityFilter {
    fn allows(&self, frame: &RoutedFrame) -> bool;
}

impl<F> VisibilityFilter for F
where
    F: Fn(&RoutedFrame) -> bool + 'static,
{
    fn allows(&self, frame: &RoutedFrame) -> bool {
        self(frame)
    }
}

/// Visibility filter that allows all routed frames.
#[derive(Clone, Copy, Debug, Default)]
pub struct AllowAll;

impl VisibilityFilter for AllowAll {
    fn allows(&self, _frame: &RoutedFrame) -> bool {
        true
    }
}

/// A transport-agnostic connection registered with the bus.
pub struct Connection {
    pub(crate) metadata: PendingConnectionMetadata,
    pub(crate) sink: Box<dyn ConnectionSink>,
    pub(crate) visibility_filter: Box<dyn VisibilityFilter>,
}

impl Connection {
    /// Creates a connection with an allow-all visibility filter.
    #[must_use]
    pub fn new(metadata: PendingConnectionMetadata, sink: Box<dyn ConnectionSink>) -> Self {
        Self {
            metadata,
            sink,
            visibility_filter: Box::new(AllowAll),
        }
    }

    /// Installs a custom visibility filter for this connection.
    #[must_use]
    pub fn with_visibility_filter(mut self, filter: Box<dyn VisibilityFilter>) -> Self {
        self.visibility_filter = filter;
        self
    }

    /// Returns immutable metadata for the connection.
    #[must_use]
    pub fn metadata(&self) -> &PendingConnectionMetadata {
        &self.metadata
    }
}

/// Summary of one routing operation.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RouteReport {
    pub delivered_to: Vec<ConnectionId>,
    pub blocked_by_filter: Vec<ConnectionId>,
    pub skipped_by_subscription: Vec<ConnectionId>,
    pub failed_deliveries: Vec<DeliveryFailure>,
}

/// One failed sink delivery.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeliveryFailure {
    pub connection_id: ConnectionId,
    pub error: ConnectionSendError,
}

/// Error returned when the bus cannot route as requested.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RouteError {
    UnknownConnection {
        connection_id: ConnectionId,
    },
    SubscriptionDenied {
        connection_id: ConnectionId,
        reason: String,
    },
}

impl fmt::Display for RouteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownConnection { connection_id } => {
                write!(f, "unknown connection: {connection_id}")
            }
            Self::SubscriptionDenied {
                connection_id,
                reason,
            } => write!(f, "subscription denied for {connection_id}: {reason}"),
        }
    }
}

impl Error for RouteError {}

/// Error returned by connection sinks when a delivery fails.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConnectionSendError {
    message: String,
}

impl ConnectionSendError {
    /// Creates a new send error with a human-readable message.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// Returns the error message.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ConnectionSendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl Error for ConnectionSendError {}
