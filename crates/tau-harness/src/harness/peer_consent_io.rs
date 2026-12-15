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
    policy: &super::peer_access::Access,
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
    policy: &super::peer_access::Access,
    canceled: &Arc<AtomicBool>,
) -> Result<(PeerConsentSnapshot, AdmittedSocket), &'static str> {
    exchange(target, probe, policy, canceled, true)
}

fn exchange(
    target: &SessionId,
    mut probe: PeerConsentProbe,
    policy: &super::peer_access::Access,
    canceled: &Arc<AtomicBool>,
    is_send: bool,
) -> Result<(PeerConsentSnapshot, AdmittedSocket), &'static str> {
    let deadline = Instant::now()
        + if is_send {
            super::subagents_tool::EXTERNAL_AGENT_MESSAGE_RESULT_TIMEOUT
        } else {
            Duration::from_secs(5)
        };
    let mut socket = connect(target, policy, canceled, deadline)?.ok_or("peer unavailable")?;
    probe.directions = policy.directions(&socket.target.project_root);
    let _guard = policy.register(
        probe.request.to_string(),
        target.clone(),
        Some(Box::new(probe.clone())),
        deadline,
        canceled,
    );
    let snapshot = confirm_peer_identity(&mut socket.peer, target, probe, || {
        remaining(deadline, canceled)
    })?;
    if !message_target_still_permitted(&socket.target, policy, deadline, canceled) {
        return Err("peer unavailable");
    }
    Ok((snapshot, socket))
}

fn remaining(deadline: Instant, canceled: &AtomicBool) -> Result<Duration, &'static str> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|_| !canceled.load(Ordering::Acquire))
        .ok_or("peer unavailable")
}

fn connect(
    target: &SessionId,
    policy: &super::peer_access::Access,
    canceled: &Arc<AtomicBool>,
    deadline: Instant,
) -> Result<Option<AdmittedSocket>, &'static str> {
    let remaining = || remaining(deadline, canceled);
    let lookup = bounded_permitted_message_target(target.as_str(), deadline, canceled, policy)
        .map_err(|_| "peer unavailable")?;
    let MessageTargetLookup::Found(binding) = lookup else {
        return Ok(None);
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
        .map_err(|_| "peer unavailable")?;
    if !revision.is_some_and(|v| v.supports_directional_peers())
        || !message_target_still_permitted(&binding, policy, deadline, canceled)
    {
        return Err("peer unavailable");
    }
    Ok(Some(AdmittedSocket {
        revision,
        peer,
        target: binding,
        deadline,
    }))
}

/// Ask the live owner of the caller claim to confirm this exact operation.
pub(super) fn confirm(
    request: &tau_proto::PeerSessionProbe,
    policy: &super::peer_access::Access,
    canceled: &Arc<AtomicBool>,
    deadline: Instant,
) -> Result<bool, &'static str> {
    let Some(mut socket) = connect(&request.session_id, policy, canceled, deadline)? else {
        return Ok(false);
    };
    socket
        .peer
        .set_write_timeout(remaining(deadline, canceled)?)
        .map_err(|_| "peer unavailable")?;
    socket
        .peer
        .send(&HarnessInputMessage::PeerSessionProbe(request.clone()))
        .map_err(|_| "peer unavailable")?;
    loop {
        match socket
            .peer
            .recv_timeout(remaining(deadline, canceled)?.min(Duration::from_millis(100)))
            .map_err(|_| "peer unavailable")?
        {
            tau_socket::SocketReceive::Timeout => {}
            tau_socket::SocketReceive::Message {
                message: HarnessOutputMessage::PeerSessionProbeResult(result),
            } if result.request_id == request.request_id
                && !result.incomplete
                && message_target_still_permitted(&socket.target, policy, deadline, canceled) =>
            {
                return Ok(result.available);
            }
            _ => return Err("peer unavailable"),
        }
    }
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
            _ => return Err("peer unavailable"),
        }
    }
}
