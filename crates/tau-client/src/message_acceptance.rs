//! Nonblocking opt-in incoming message acceptance.

use std::sync::atomic::{AtomicU64, Ordering};

use tau_proto::{
    HarnessInputMessage, MessageAcceptanceMode, MessageAcceptanceRequest, MessageDelivered,
    ProtocolVersion, RawMessagePublisherId, SessionId,
};

use crate::{ClientError, ClientHandle};

/// Bounded request sender; the manual receive loop owns correlated results.
///
/// Retain the submitted semantic message until its result arrives. An output
/// error, timeout, cancellation or disconnect is not a negative
/// acknowledgement. Retrying the same message ID and content is safe within
/// retained history; never fall back to ordinary report emission.
#[derive(Clone)]
pub struct MessageAcceptanceClient {
    /// Existing configured runtime's bounded detached writer.
    handle: ClientHandle,
}

impl MessageAcceptanceClient {
    /// Attach without performing I/O or registering a separate receive loop.
    #[must_use]
    pub fn new(handle: ClientHandle) -> Self {
        Self { handle }
    }

    /// Query this configured publisher's current scheduler-owned IDs after
    /// Ready.
    ///
    /// Assumes protocol 25.1 core; there is no old-core fallback. The ordinary
    /// receive loop receives `MessagePendingResult` with the returned
    /// correlation. Keep unresolved submissions charged separately: a
    /// snapshot cannot settle acceptance attempts still in flight. Merge
    /// accepted pending IDs by ID, not by attempt, and retain their payload
    /// sizes locally. Unknown, lost results and output errors are not
    /// evidence of retirement or delivery.
    pub fn start_pending_request(
        &self,
        session_id: SessionId,
        agent_id: tau_proto::AgentId,
    ) -> Result<String, ClientError> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let request_id = format!("message-pending-{}", NEXT.fetch_add(1, Ordering::Relaxed));
        self.handle
            .send_detached(HarnessInputMessage::MessagePendingRequest(
                tau_proto::MessagePendingRequest {
                    request_id: request_id.clone(),
                    session_id,
                    agent_id,
                },
            ))?;
        Ok(request_id)
    }

    /// Enqueue after Ready and return correlation for
    /// `MessageAcceptanceResult`.
    ///
    /// Missing or incompatible Configure revision fails locally without
    /// sending. Successful enqueue is not acceptance. Only `Accepted`
    /// establishes that the recipient owns input, without any filesystem or
    /// execution guarantee.
    pub fn start_request(
        &self,
        session_id: SessionId,
        report: MessageDelivered<RawMessagePublisherId>,
        harness_protocol_version: Option<ProtocolVersion>,
    ) -> Result<String, ClientError> {
        self.start_request_with_mode(
            session_id,
            report,
            harness_protocol_version,
            MessageAcceptanceMode::AcceptNew,
        )
    }

    /// Consult retained acceptance without admitting new input.
    ///
    /// Use after local policy declines new traffic while still allowing a
    /// matching retry. The same serialized core admission point waits behind
    /// earlier pending submissions; this is not a separate lookup followed by
    /// an emit. Unavailable authoritative history produces `Unknown`, never an
    /// inferred absence. Rejection refuses this RPC, not every earlier attempt.
    /// As with `start_request`, unsupported runtimes fail before enqueueing.
    pub fn start_existing_request(
        &self,
        session_id: SessionId,
        report: MessageDelivered<RawMessagePublisherId>,
        harness_protocol_version: Option<ProtocolVersion>,
    ) -> Result<String, ClientError> {
        self.start_request_with_mode(
            session_id,
            report,
            harness_protocol_version,
            MessageAcceptanceMode::ExistingOnly,
        )
    }

    /// Share version gating, correlation and bounded enqueue for both policies.
    fn start_request_with_mode(
        &self,
        session_id: SessionId,
        report: MessageDelivered<RawMessagePublisherId>,
        harness_protocol_version: Option<ProtocolVersion>,
        mode: MessageAcceptanceMode,
    ) -> Result<String, ClientError> {
        validate_version(harness_protocol_version)?;
        if report.reply_handle.is_some()
            && !harness_protocol_version.is_some_and(ProtocolVersion::supports_outbound_dispatch)
        {
            return Err(ClientError::handler(
                "native reply addresses require protocol 29.14",
            ));
        }
        if report.source_locator.is_some()
            && !harness_protocol_version.is_some_and(ProtocolVersion::supports_channel_routes)
        {
            return Err(ClientError::handler(
                "source locators require channel route support",
            ));
        }
        let rich_content = !report.attributes.is_empty()
            || report.incoming_notice.as_ref().is_some_and(|attachment| {
                let notice = attachment.notice();
                notice.notice_role() != &tau_proto::NoticeRole::Advisory
                    || !notice.custom_attributes().is_empty()
            });
        if rich_content
            && !harness_protocol_version.is_some_and(|version| {
                matches!(version.major, 25..=29) || (version.major == 24 && version.minor >= 1)
            })
        {
            return Err(ClientError::handler(
                "rich producer content requires harness protocol 25 through 29, or 24.1 and later in major 24",
            ));
        }
        if report.connection_id.is_some()
            && !harness_protocol_version
                .is_some_and(|version| matches!(version.major, 24..=29) || version.minor >= 4)
        {
            return Err(ClientError::handler(
                "connection display IDs require harness protocol 23.4 or later in major 23",
            ));
        }
        if report.incoming_notice.is_some()
            && !harness_protocol_version
                .is_some_and(|version| matches!(version.major, 24..=29) || version.minor >= 3)
        {
            return Err(ClientError::handler(
                "incoming notices require harness protocol 23.3 or later in major 23",
            ));
        }
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let request_id = format!(
            "message-acceptance-{}",
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        self.handle
            .send_detached(HarnessInputMessage::MessageAcceptanceRequest(Box::new(
                MessageAcceptanceRequest {
                    request_id: request_id.clone(),
                    session_id,
                    mode,
                    report,
                },
            )))?;
        Ok(request_id)
    }
}

/// Gate the new wire shape before any output on older or unknown runtimes.
fn validate_version(version: Option<ProtocolVersion>) -> Result<(), ClientError> {
    if !version.is_some_and(|version| {
        matches!(version.major, 24..=29) || (version.major == 23 && version.minor >= 2)
    }) {
        return Err(ClientError::handler(
            "canonical message acceptance requires harness protocol 24 through 29, or 23.2 and later in major 23",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
