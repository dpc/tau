//! Bind policy to the startup project, not the direction of the socket.
//! Only an exact, live, one-shot probe callback can unlock a snapshot.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tau_config::inter_session_policy::InterSessionPolicy;
use tau_proto::peer_consent::{PeerConsentProbe, PeerDirections};
use tau_proto::peer_lane::PeerLaneOperation;
use tau_proto::{ConnectionId, HarnessOutputMessage, PeerProbeOrigin, PeerSessionProbe, SessionId};

use super::{Harness, PeerIoPermit, SessionGeneration};
use crate::event::{HarnessCommand, HarnessEvent};

#[derive(Clone, Default)]
pub(super) struct PendingProbes(Arc<Mutex<HashMap<String, Pending>>>);

struct Pending {
    /// Exact echo expected from the target.
    confirmation: PeerProbeOrigin,
    /// Absolute caller deadline.
    deadline: Instant,
    /// Shared cancellation of the originating operation.
    canceled: Arc<AtomicBool>,
}

/// Removes unconfirmed capabilities on every exit from a socket exchange.
pub(crate) struct ProbeGuard(PendingProbes, String);
impl Drop for ProbeGuard {
    fn drop(&mut self) {
        self.0.0.lock().expect("probe registry").remove(&self.1);
    }
}

/// Captured before a bounded job leaves the dispatcher.
#[derive(Clone)]
pub(crate) struct Access {
    /// Authoritative local startup project.
    root: PathBuf,
    /// Accepted settings for this process.
    policy: InterSessionPolicy,
    /// Allowed logical directions relative to this end.
    scope: PeerDirections,
    /// Per-harness callback authority.
    pending: PendingProbes,
}
impl Access {
    #[cfg(test)]
    pub(crate) fn fixture(policy: InterSessionPolicy) -> Self {
        Self {
            root: "/local".into(),
            policy,
            scope: PeerDirections::Outgoing,
            pending: Default::default(),
        }
    }
    pub(crate) fn directions(&self, remote: &Path) -> Option<PeerDirections> {
        use PeerDirections::*;
        match (
            self.scope != Incoming && self.policy.outgoing(&self.root, remote),
            self.scope != Outgoing && self.policy.incoming(&self.root, remote),
        ) {
            (true, true) => Some(Either),
            (true, false) => Some(Outgoing),
            (false, true) => Some(Incoming),
            _ => None,
        }
    }
    pub(crate) fn allows(&self, remote: &Path) -> bool {
        self.directions(remote).is_some()
    }

    pub(crate) fn register(
        &self,
        id: String,
        target: SessionId,
        probe: Option<Box<PeerConsentProbe>>,
        deadline: Instant,
        canceled: &Arc<AtomicBool>,
    ) -> ProbeGuard {
        self.pending.0.lock().expect("probe registry").insert(
            id.clone(),
            Pending {
                confirmation: PeerProbeOrigin::Confirm { target, probe },
                deadline,
                canceled: canceled.clone(),
            },
        );
        ProbeGuard(self.pending.clone(), id)
    }
}

/// Authentication result returned to the owning dispatcher.
pub(crate) struct Verified {
    client: ConnectionId,
    generation: SessionGeneration,
    request: PeerSessionProbe,
    /// Bound authentication to the worker's deadline, including dispatcher
    /// backlog.
    deadline: Instant,
    /// None means the authentication job failed before a decision.
    authorized: Option<bool>,
    _permit: PeerIoPermit,
}

impl Harness {
    pub(crate) fn peer_access(&self, scope: PeerDirections) -> Access {
        Access {
            root: self.session_runtime.project_root.clone(),
            policy: self.config.accepted_harness_settings.inter_session.clone(),
            scope,
            pending: self.peer_messaging.probes.clone(),
        }
    }
    fn compatible_peer(&self, client: &ConnectionId) -> bool {
        self.peer_messaging
            .external_message_peer_versions
            .get(client)
            .is_some_and(|v| v.supports_directional_peers())
    }
    fn answer_probe(&mut self, client: &ConnectionId, request_id: String, available: Option<bool>) {
        let _ = self.runtime_io.bus.send_to(
            client,
            None,
            HarnessOutputMessage::PeerSessionProbeResult(tau_proto::PeerSessionProbeResult {
                request_id,
                available: available.unwrap_or(false),
                incomplete: available.is_none(),
            }),
        );
    }
    pub(super) fn handle_session_probe(
        &mut self,
        client: &ConnectionId,
        request: PeerSessionProbe,
    ) {
        if !self.peer_messaging.external_message_peers.contains(client) {
            return;
        }
        let current = &self.session_runtime.current_session_id;
        let mut available = false;
        if self.compatible_peer(client) && request.session_id == *current {
            match request.origin {
                Some(PeerProbeOrigin::Discover(caller)) if caller != *current => {
                    self.authenticate_probe(
                        client,
                        caller,
                        request.request_id,
                        None,
                        PeerDirections::Incoming,
                    );
                    return;
                }
                Some(origin @ PeerProbeOrigin::Confirm { .. }) => {
                    available = self.consume_probe(&request.request_id, &origin);
                }
                Some(PeerProbeOrigin::Discover(_)) => {
                    available = self.consume_probe(
                        &request.request_id,
                        &PeerProbeOrigin::Confirm {
                            target: current.clone(),
                            probe: None,
                        },
                    ) && self.has_peer_entrypoint();
                }
                None => {}
            }
        }
        self.answer_probe(client, request.request_id, Some(available));
    }
    fn consume_probe(&self, id: &str, origin: &PeerProbeOrigin) -> bool {
        self.peer_messaging
            .probes
            .0
            .lock()
            .expect("probe registry")
            .remove(id)
            .is_some_and(|p| {
                p.deadline > Instant::now()
                    && !p.canceled.load(Ordering::Acquire)
                    && p.confirmation == *origin
            })
    }
    pub(super) fn handle_consent_probe(
        &mut self,
        client: &ConnectionId,
        probe: Box<PeerConsentProbe>,
    ) {
        if !self.peer_messaging.external_message_peers.contains(client) {
            return;
        }
        let id = probe.request.to_string();
        // A receiver selection always describes traffic from the caller.
        // Only control or membership queries can negotiate either direction.
        let selects = matches!(probe.worker, Some(PeerLaneOperation::Select(_)))
            || probe
                .lane
                .as_ref()
                .is_some_and(|q| matches!(q.operation, PeerLaneOperation::Select(_)));
        if self.compatible_peer(client)
            && (!selects || probe.directions == Some(PeerDirections::Outgoing))
            && probe.has_consistent_selectors()
            && let Some(offer) = probe.directions
            && probe.counterparty.session != self.session_runtime.current_session_id
        {
            // Intersect the directions, swapping perspective at the receiver.
            let scope = match offer {
                PeerDirections::Outgoing => PeerDirections::Incoming,
                PeerDirections::Incoming => PeerDirections::Outgoing,
                PeerDirections::Either => PeerDirections::Either,
            };
            self.authenticate_probe(
                client,
                probe.counterparty.session.clone(),
                id,
                Some(probe),
                scope,
            );
        } else {
            self.answer_probe(client, id, Some(false))
        }
    }
    fn authenticate_probe(
        &mut self,
        client: &ConnectionId,
        caller: SessionId,
        id: String,
        probe: Option<Box<PeerConsentProbe>>,
        scope: PeerDirections,
    ) {
        let Some(permit) = PeerIoPermit::inbound(client.clone()) else {
            return self.answer_probe(client, id, None);
        };
        let request = PeerSessionProbe {
            request_id: id,
            session_id: caller,
            origin: Some(PeerProbeOrigin::Confirm {
                target: self.session_runtime.current_session_id.clone(),
                probe,
            }),
        };
        let canceled = self.inbound_cancellation(client);
        let access = self.peer_access(scope);
        let tx = self.runtime_io.tx.clone();
        let generation = self.session_runtime.current_session_generation;
        let client = client.clone();
        let deadline = Instant::now() + Duration::from_secs(5);
        std::thread::spawn(move || {
            let authorized =
                super::peer_consent_io::confirm(&request, &access, &canceled, deadline).ok();
            let _ = tx.send(HarnessEvent::Command(HarnessCommand::PeerProbeVerified(
                Box::new(Verified {
                    client,
                    generation,
                    request,
                    authorized,
                    deadline,
                    _permit: permit,
                }),
            )));
        });
    }
    pub(super) fn inbound_cancellation(&mut self, client: &ConnectionId) -> Arc<AtomicBool> {
        let canceled = Arc::new(AtomicBool::new(false));
        let pending = self
            .peer_messaging
            .inbound_peer_io_cancellations
            .entry(client.clone())
            .or_default();
        pending.retain(|p| p.strong_count() > 0);
        pending.push(Arc::downgrade(&canceled));
        canceled
    }
    pub(super) fn finish_peer_probe(&mut self, v: Verified) {
        if self.session_runtime.current_session_generation != v.generation
            || !self.compatible_peer(&v.client)
        {
            return;
        }
        let live = v.authorized.filter(|_| Instant::now() < v.deadline);
        if live == Some(true)
            && let Some(PeerProbeOrigin::Confirm {
                probe: Some(probe), ..
            }) = v.request.origin
        {
            let mut snapshot = self.peer_consent_snapshot(&probe);
            if probe.lane.is_none() && probe.directions == Some(PeerDirections::Outgoing) {
                let origin = &probe.counterparty;
                snapshot.selection = match &probe.worker {
                    None => self.direct_landing(origin, &origin.main),
                    Some(PeerLaneOperation::Select(actor)) if actor.agent != origin.main.agent => {
                        self.direct_landing(origin, actor)
                    }
                    _ => None,
                };
            }
            let _ = self.runtime_io.bus.send_to(
                &v.client,
                None,
                HarnessOutputMessage::PeerConsentSnapshot(Box::new(snapshot)),
            );
        } else {
            self.answer_probe(
                &v.client,
                v.request.request_id,
                live.map(|allowed| allowed && self.has_peer_entrypoint()),
            );
        }
    }
}
