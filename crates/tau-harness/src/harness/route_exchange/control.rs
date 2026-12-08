//! Read-only peer status or a nudge to verify a transition over a fresh socket.
use super::*;
impl Harness {
    pub(super) fn route_reply(
        &mut self,
        client: &ConnectionId,
        nonce: ObservationId,
        outcome: RouteDisposition,
    ) {
        let _ = self.runtime_io.bus.send_to(
            client,
            None,
            tau_proto::HarnessOutputMessage::PeerRouteResponse(Box::new(PeerRouteResponse {
                nonce,
                outcome,
            })),
        );
    }
    pub(in crate::harness) fn handle_peer_route_query(
        &mut self,
        client: &ConnectionId,
        q: PeerRouteQuery,
    ) {
        if !self
            .peer_messaging
            .external_message_peer_versions
            .get(client)
            .is_some_and(|v| v.supports_route_requests())
            || !self.peer_messaging.external_message_peers.contains(client)
        {
            return;
        }
        let unavailable = RouteDisposition::Unavailable;
        if q.operation == RouteExchange::Read {
            // A preexisting B grant is returned only after B verifies A on its
            // own callback. A Read alone cannot discover unrelated grants.
            let status =
                if q.phase == RoutePhase::Decision && self.reciprocal_request(&q.key).is_none() {
                    unavailable
                } else {
                    self.peer_route_status(&q.key, q.phase)
                };
            self.route_reply(client, q.nonce, status);
            return;
        }
        let (local, remote) = match q.phase {
            RoutePhase::Request => (&q.key.destination, &q.key.origin),
            RoutePhase::Decision => (&q.key.origin, &q.key.destination),
        };
        if self.local_route_endpoint().as_ref() != Some(local)
            || q.key.origin.session == q.key.destination.session
            || q.key.origin.main == q.key.author
            || q.key.destination.main == q.key.target
            || self.peer_messaging.route_exchanges.values().any(|p| {
                p.key == q.key && p.phase == q.phase && matches!(p.action, Advance::Inbound(..))
            })
            || (q.phase == RoutePhase::Decision && self.origin_route(&q.key).is_none())
        {
            self.route_reply(client, q.nonce, unavailable);
            return;
        }
        let read = PeerRouteQuery {
            nonce: ObservationId::random(),
            operation: RouteExchange::Read,
            ..q.clone()
        };
        if self
            .start_route_exchange(
                read,
                remote.clone(),
                Advance::Inbound(client.clone(), q.nonce),
            )
            .is_err()
        {
            self.route_reply(client, q.nonce, unavailable);
        }
    }
    pub(in crate::harness) fn peer_route_observed(
        &mut self,
        nonce: ObservationId,
        result: io::ExchangeResult,
    ) {
        let Some(p) = self.peer_messaging.route_exchanges.remove(&nonce) else {
            return;
        };
        if p.generation != self.session_runtime.current_session_generation {
            return;
        }
        let d = result.unwrap_or(RouteDisposition::Unavailable);
        match p.action {
            Advance::Outbound => {
                if d == RouteDisposition::Unavailable {
                    let request = match p.phase {
                        RoutePhase::Request => self.origin_route(&p.key),
                        RoutePhase::Decision => self.reciprocal_request(&p.key),
                    };
                    if let Some(r) = request {
                        self.emit_info_important(&format!("Peer route notification was not confirmed. Retry route notify(request={}).", r.id));
                    }
                }
                if p.phase == RoutePhase::Request
                    && matches!(d, RouteDisposition::Granted(_) | RouteDisposition::Rejected)
                    && let Err(why) = self.deliver_final_peer_decision(p.key.clone(), d, None)
                {
                    self.report_missing_final_receipt(&p.key, why);
                }
            }
            Advance::Inbound(client, id) => {
                if !self.peer_messaging.external_message_peers.contains(&client) {
                    return;
                }
                let ack = Some((client.clone(), id));
                let result = match p.phase {
                    RoutePhase::Request if d == RouteDisposition::Granted(p.key.grant) => {
                        self.admit_remote_route_request(p.key, ack)
                    }
                    RoutePhase::Decision
                        if matches!(
                            d,
                            RouteDisposition::Granted(_) | RouteDisposition::Rejected
                        ) =>
                    {
                        self.deliver_final_peer_decision(p.key, d, ack)
                    }
                    _ => Err("peer did not confirm the transition"),
                };
                match result {
                    Ok(None) => {}
                    other => self.route_reply(
                        &client,
                        id,
                        other
                            .ok()
                            .flatten()
                            .unwrap_or(RouteDisposition::Unavailable),
                    ),
                }
            }
        }
    }
    pub(super) fn report_missing_final_receipt(&mut self, key: &PeerRouteKey, reason: &str) {
        if self.origin_route(key).is_some() {
            self.emit_info_important(&format!(
                "Worker decision notice pending ({reason}). Retry route notify(request={}).",
                key.request
            ));
        }
    }
    pub(in crate::harness) fn nudge_route(
        &mut self,
        key: PeerRouteKey,
        phase: RoutePhase,
    ) -> Result<(), &'static str> {
        let remote = match phase {
            RoutePhase::Request => key.destination.clone(),
            RoutePhase::Decision => key.origin.clone(),
        };
        let q = PeerRouteQuery {
            nonce: ObservationId::random(),
            key,
            phase,
            operation: RouteExchange::Notify,
        };
        self.start_route_exchange(q, remote, Advance::Outbound)
    }
}
