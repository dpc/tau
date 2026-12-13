//! Directed, correlated resource discovery and fresh-input routing.
use std::sync::atomic::{AtomicU64, Ordering};

use tau_proto::channel_route::{ChannelRouteOperation, ChannelRouteRequest, OutboundRequest};
use tau_proto::{HarnessInputMessage, ProtocolVersion, SessionId};

use crate::{ClientError, ClientHandle};

/// Attach to a configured message bridge's writer; results arrive in its normal
/// read loop.
#[derive(Clone)]
pub struct ChannelRouteClient {
    handle: ClientHandle,
}
impl ChannelRouteClient {
    /// Construct a client without activating routing or performing I/O.
    pub fn new(handle: ClientHandle) -> Self {
        Self { handle }
    }
    /// Enqueue a negotiated request. A timeout or `Unknown` is not a fallback
    /// to ordinary delivery.
    pub fn start(
        &self,
        session_id: SessionId,
        operation: ChannelRouteOperation,
        configured_version: Option<ProtocolVersion>,
    ) -> Result<String, ClientError> {
        if matches!(&operation, ChannelRouteOperation::Outbound { request: OutboundRequest::Offer { destination } } if destination.requestable)
            && !configured_version.is_some_and(ProtocolVersion::supports_requestable_offers)
        {
            return Err(ClientError::handler(
                "requestable native offers require protocol 29.23",
            ));
        }
        if matches!(operation, ChannelRouteOperation::Handoff { .. })
            && !configured_version.is_some_and(ProtocolVersion::supports_live_handoff)
        {
            return Err(ClientError::handler("live handoff requires protocol 29.19"));
        }
        if matches!(
            operation,
            ChannelRouteOperation::PublishMutation { .. }
                | ChannelRouteOperation::PublishSent { .. }
                | ChannelRouteOperation::RetireBase { .. }
        ) && !configured_version.is_some_and(ProtocolVersion::supports_directed_message_facts)
        {
            return Err(ClientError::handler(
                "directed native facts require protocol 29.16",
            ));
        }
        if matches!(operation, ChannelRouteOperation::Admit { .. })
            && !configured_version.is_some_and(ProtocolVersion::supports_native_admission)
        {
            return Err(ClientError::handler(
                "native admission requires protocol 29.42",
            ));
        }
        if matches!(operation, ChannelRouteOperation::Reconcile { .. })
            && !configured_version.is_some_and(ProtocolVersion::supports_native_reconciliation)
        {
            return Err(ClientError::handler(
                "native reconciliation requires protocol 29.42",
            ));
        }
        if matches!(operation, ChannelRouteOperation::Outbound { .. })
            && !configured_version.is_some_and(ProtocolVersion::supports_outbound_dispatch)
        {
            return Err(ClientError::handler(
                "outbound dispatch requires protocol 29.14",
            ));
        }
        if !configured_version.is_some_and(ProtocolVersion::supports_channel_routes) {
            return Err(ClientError::handler(
                "channel routing requires a negotiated capable harness",
            ));
        }
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let request_id = format!("route-{}", NEXT.fetch_add(1, Ordering::Relaxed));
        self.handle
            .send_detached(HarnessInputMessage::ChannelRouteRequest(Box::new(
                ChannelRouteRequest {
                    request_id: request_id.clone(),
                    session_id,
                    operation,
                },
            )))?;
        Ok(request_id)
    }
    /// Publish a frozen report only to its original selected and loaded
    /// recipient. Read `MessageAcceptanceResult` on the normal loop. Preserve
    /// its Unknown/duplicate outcomes.
    pub fn accept_pinned(
        &self,
        request: tau_proto::channel_route::PinnedMessageAcceptance,
        configured_version: Option<ProtocolVersion>,
    ) -> Result<(), ClientError> {
        validate_pin(&request, configured_version)?;
        self.handle
            .send_detached(HarnessInputMessage::PinnedMessageAcceptance(Box::new(
                request,
            )))
    }

    /// Try to admit exactly this pinned request to the shared detached FIFO.
    /// An error means the frame never entered the FIFO. Move the returned
    /// ticket outside the publication fence and off the reader before waiting.
    /// Use a distinct 1–128 byte UTF-8 request ID for each outstanding host
    /// reply. `Overloaded` means the 8 MiB frame or aggregate limit, 64-frame
    /// FIFO, or 64 outstanding checked-write slots would be exceeded.
    pub fn try_accept_pinned(
        &self,
        request: tau_proto::channel_route::PinnedMessageAcceptance,
        configured_version: Option<ProtocolVersion>,
    ) -> Result<crate::PinnedWriteTicket, ClientError> {
        validate_pin(&request, configured_version)?;
        self.handle.admit_checked_pin(request)
    }
}

fn validate_pin(
    request: &tau_proto::channel_route::PinnedMessageAcceptance,
    configured_version: Option<ProtocolVersion>,
) -> Result<(), ClientError> {
    if request.reconciliation.is_some()
        && !configured_version.is_some_and(ProtocolVersion::supports_native_reconciliation)
    {
        return Err(ClientError::handler(
            "native reconciliation requires protocol 29.42",
        ));
    }
    if !configured_version.is_some_and(ProtocolVersion::supports_channel_routes) {
        return Err(ClientError::handler(
            "pinned acceptance requires a negotiated capable harness",
        ));
    }
    Ok(())
}
