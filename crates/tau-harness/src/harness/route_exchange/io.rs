//! A route notification is only a nudge. Read the exact journal owner's state
//! on an independently admitted socket before publishing local guidance.
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::*;
use crate::event::{HarnessCommand, HarnessEvent};
use crate::harness::peer_consent_io::observe;
use crate::harness::subagents_tool::PeerIoPermit;

pub(super) type ExchangeResult = Result<RouteDisposition, &'static str>;
impl Harness {
    pub(in crate::harness) fn start_route_exchange(
        &mut self,
        query: PeerRouteQuery,
        remote: PeerEndpoint,
        action: Advance,
    ) -> Result<(), &'static str> {
        let permit = match &action {
            Advance::Outbound => PeerIoPermit::outbound(),
            Advance::Inbound(client, _) => PeerIoPermit::inbound(client.clone()),
        }
        .ok_or("peer route control busy")?;
        let nonce = query.nonce;
        let policy = self.config.accepted_harness_settings.inter_session.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        if let Advance::Inbound(client, _) = &action {
            let handles = self
                .peer_messaging
                .inbound_peer_io_cancellations
                .entry(client.clone())
                .or_default();
            handles.retain(|p| p.strong_count() > 0);
            handles.push(Arc::downgrade(&cancel));
        }
        self.peer_messaging
            .peer_io_cancellations
            .retain(|p| p.strong_count() > 0);
        self.peer_messaging
            .peer_io_cancellations
            .push(Arc::downgrade(&cancel));
        let tx = self.runtime_io.tx.clone();
        let local = self
            .local_route_endpoint()
            .ok_or("local main unavailable")?;
        self.peer_messaging.route_exchanges.insert(
            nonce,
            PendingExchange {
                key: query.key.clone(),
                phase: query.phase,
                action,
                generation: self.session_runtime.current_session_generation,
            },
        );
        std::thread::spawn(move || {
            let _permit = permit;
            let result = exchange(query, local, remote, &policy, &cancel);
            let _ = tx.send(HarnessEvent::Command(HarnessCommand::PeerRouteObserved(
                nonce, result,
            )));
        });
        Ok(())
    }
}
pub(in crate::harness) fn exchange(
    query: PeerRouteQuery,
    local: PeerEndpoint,
    remote: PeerEndpoint,
    policy: &tau_config::inter_session_policy::InterSessionPolicy,
    cancel: &Arc<AtomicBool>,
) -> ExchangeResult {
    let probe = tau_proto::peer_consent::PeerConsentProbe {
        request: ObservationId::random(),
        counterparty: local,
        lane: None,
        worker: None,
    };
    let (snapshot, mut socket) = observe(&remote.session, probe, policy, cancel)?;
    if snapshot.endpoint.as_ref() != Some(&remote)
        || !socket
            .revision
            .is_some_and(tau_proto::ProtocolVersion::supports_route_requests)
    {
        return Err("exact peer changed or lacks route requests");
    }
    if !crate::runtime_dir::message_target_still_permitted(
        &socket.target,
        policy,
        socket.deadline,
        cancel,
    ) {
        return Err("peer no longer permitted");
    }
    let nonce = query.nonce;
    socket
        .peer
        .send(&tau_proto::HarnessInputMessage::PeerRouteQuery(Box::new(
            query,
        )))
        .map_err(|_| "peer route unavailable")?;
    loop {
        let timeout = socket
            .deadline
            .checked_duration_since(Instant::now())
            .filter(|_| !cancel.load(Ordering::Acquire))
            .ok_or("peer route request timed out")?;
        match socket
            .peer
            .recv_timeout(timeout.min(Duration::from_millis(100)))
            .map_err(|_| "peer route unavailable")?
        {
            tau_socket::SocketReceive::Timeout => {}
            tau_socket::SocketReceive::Message {
                message: tau_proto::HarnessOutputMessage::PeerRouteResponse(response),
            } if response.nonce == nonce
                && crate::runtime_dir::message_target_still_permitted(
                    &socket.target,
                    policy,
                    socket.deadline,
                    cancel,
                ) =>
            {
                return Ok(response.outcome);
            }
            _ => return Err("unexpected peer route response"),
        }
    }
}
