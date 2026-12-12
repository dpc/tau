//! Read the remote half of a grant from its owning exact-session harness.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tau_proto::peer_consent::{PeerConsentProbe, PeerConsentSnapshot};
use tau_proto::{HarnessInputMessage, HarnessOutputMessage, SessionId};

use super::subagents_tool::{await_exact_session_acceptance, bounded_permitted_message_target};
use crate::runtime_dir::{MessageTargetLookup, message_target_still_permitted, socket_path};

/// Query exactly one peer, rechecking live claim, revision and operator policy
/// before disclosing the caller's identity. Never emit an ordinary message.
pub(super) fn query(
    target: &SessionId,
    probe: PeerConsentProbe,
    policy: &tau_config::inter_session_policy::InterSessionPolicy,
    canceled: &Arc<AtomicBool>,
) -> Result<PeerConsentSnapshot, &'static str> {
    exchange(target, probe, policy, canceled, false).map(|(snapshot, _)| snapshot)
}

/// Original exact peer socket, held only for the lifetime of one send attempt.
pub(crate) struct AdmittedSocket {
    /// Actual revision confirmed by the original peer socket.
    pub(super) revision: Option<tau_proto::ProtocolVersion>,
    pub(super) peer: tau_socket::SocketPeer,
    pub(super) target: crate::runtime_dir::PermittedMessageTarget,
    pub(super) deadline: Instant,
}

/// Keep the selected socket open until the caller approves or discards this one
/// send.
pub(super) fn observe(
    target: &SessionId,
    probe: PeerConsentProbe,
    policy: &tau_config::inter_session_policy::InterSessionPolicy,
    canceled: &Arc<AtomicBool>,
) -> Result<(PeerConsentSnapshot, AdmittedSocket), &'static str> {
    exchange(target, probe, policy, canceled, true)
}

fn exchange(
    target: &SessionId,
    mut probe: PeerConsentProbe,
    policy: &tau_config::inter_session_policy::InterSessionPolicy,
    canceled: &Arc<AtomicBool>,
    is_send: bool,
) -> Result<(PeerConsentSnapshot, AdmittedSocket), &'static str> {
    let deadline = Instant::now()
        + if is_send {
            super::subagents_tool::EXTERNAL_AGENT_MESSAGE_RESULT_TIMEOUT
        } else {
            Duration::from_secs(5)
        };
    let remaining = || {
        deadline
            .checked_duration_since(Instant::now())
            .filter(|_| !canceled.load(Ordering::Acquire))
            .ok_or("peer consent query expired")
    };
    let lookup = bounded_permitted_message_target(target.as_str(), deadline, canceled, policy)
        .map_err(|_| "peer unavailable")?;
    let MessageTargetLookup::Found(binding) = lookup else {
        return Err("peer unavailable");
    };
    let mut peer = tau_socket::SocketPeer::connect_with_io_timeout(
        socket_path(binding.harness_path()),
        remaining()?,
    )
    .map_err(|_| "peer unavailable")?;
    peer.set_write_timeout(remaining()?)
        .map_err(|_| "peer unavailable")?;
    peer.send(&HarnessInputMessage::Hello(tau_proto::Hello {
        declaration_inspection: false,
        build_identity: None,
        protocol_version: tau_proto::PROTOCOL_VERSION,
        client_name: tau_proto::ExtensionName::parse(super::EXTERNAL_AGENT_MESSAGE_CLIENT_NAME)
            .expect("peer role"),
        client_kind: tau_proto::ClientKind::External,
        expected_session_id: Some(target.clone()),
        capabilities: Default::default(),
    }))
    .map_err(|_| "peer unavailable")?;
    let revision = await_exact_session_acceptance(&mut peer, target, deadline, canceled)
        .map_err(|_| "peer admission failed")?;
    if matches!(
        probe.worker,
        Some(tau_proto::peer_lane::PeerLaneOperation::RequestMember { .. })
    ) && !revision.is_some_and(|v| v.supports_route_requests())
    {
        return Err("peer does not support worker route requests");
    }
    if is_send && probe.lane.is_some() && !revision.is_some_and(|v| v.supports_worker_routes()) {
        probe.worker = None;
    }
    if !revision.is_some_and(|v| {
        v.supports_peer_consent()
            && (probe.lane.is_none() || v.supports_connected_messages())
            && (probe.worker.is_none() || v.supports_worker_routes())
    }) {
        return Err("peer does not support connected lanes");
    }
    if is_send
        && probe.lane.is_none()
        && probe.worker.is_none()
        && !revision.is_some_and(|v| v.supports_direct_peer_messages())
    {
        return Err("peer requires explicit session_connect before messaging");
    }
    if !message_target_still_permitted(&binding, policy, deadline, canceled) {
        return Err("peer unavailable");
    }
    let independent_lookup = matches!(
        probe.worker,
        Some(tau_proto::peer_lane::PeerLaneOperation::Member(_))
    );
    let snapshot = confirm_peer_identity(&mut peer, target, probe, remaining)?;
    if independent_lookup
        && snapshot
            .endpoint
            .as_ref()
            .is_some_and(|e| snapshot.member.as_ref() == Some(&e.main))
        && !revision.is_some_and(|v| v.supports_peer_main_delegation())
    {
        return Err("upgrade peer to support direct main delegation");
    }
    Ok((
        snapshot,
        AdmittedSocket {
            revision,
            peer,
            target: binding,
            deadline,
        },
    ))
}

fn confirm_peer_identity(
    peer: &mut tau_socket::SocketPeer,
    target: &SessionId,
    probe: PeerConsentProbe,
    remaining: impl Fn() -> Result<Duration, &'static str>,
) -> Result<PeerConsentSnapshot, &'static str> {
    let request = probe.request;
    peer.set_write_timeout(remaining()?)
        .map_err(|_| "peer unavailable")?;
    peer.send(&HarnessInputMessage::PeerConsentProbe(Box::new(probe)))
        .map_err(|_| "peer unavailable")?;
    loop {
        match peer
            .recv_timeout(remaining()?.min(Duration::from_millis(100)))
            .map_err(|_| "peer unavailable")?
        {
            tau_socket::SocketReceive::Timeout => {}
            tau_socket::SocketReceive::Message {
                message: HarnessOutputMessage::PeerConsentSnapshot(snapshot),
            } if snapshot.request == request
                && snapshot
                    .endpoint
                    .as_ref()
                    .is_some_and(|e| &e.session == target) =>
            {
                return Ok(*snapshot);
            }
            _ => return Err("peer did not confirm its identity"),
        }
    }
}
