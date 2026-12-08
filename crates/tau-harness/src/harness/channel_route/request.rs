//! Request-scoped native assignment or rejection by the actual canonical main.
use super::*;
mod receipt;
pub(in crate::harness) use receipt::RequestCompletion;

impl Harness {
    pub(in crate::harness) fn request_decided(&self, r: &RouteRequest) -> bool {
        self.session_runtime
            .agent_store
            .agent(r.worker.agent.as_str())
            .is_some_and(|a| a.route_request_decided(r.id))
    }
    pub(in crate::harness) fn asked_route(
        &self,
        owner: &AgentId,
        id: tau_proto::ObservationId,
    ) -> Option<RouteRequest> {
        self.session_runtime
            .agent_store
            .agent(owner.as_str())?
            .route_request(id)
            .cloned()
    }
    pub(in crate::harness) fn begin_route_request(
        &mut self,
        r: RouteRequest,
        attempted: String,
        call: (ToolCallId, ToolName, tau_proto::ToolType),
    ) -> Result<(), String> {
        if attempted.len() > 64 * 1024 {
            return Err("route request content exceeds 64 KiB".into());
        }
        let main = self
            .session_runtime
            .agent_store
            .agent(r.owner.agent.as_str())
            .ok_or("main is unavailable")?;
        let old = main.route_requests().find(|old| {
            if old.owner != r.owner || old.worker != r.worker || self.request_decided(old) {
                return false;
            }
            if let Some(key) = self.origin_key(old) {
                matches!(&r.destination, RouteRequestDestination::Peer { peer, target, prior:Some(grant), parent:None }
                    if key.destination == *peer && key.target == *target && key.grant == *grant)
            } else {
                old.destination == r.destination && !self.peer_request_was_assigned(old.id)
            }
        }).cloned();
        if let Some(old) = old {
            if self.origin_key(&old).is_some() {
                self.reconcile_peer_route(&old)?;
                return Err("Message not delivered. The local route was granted; checking the reciprocal decision. Retry after the remote grant.".into());
            }
            return Err(format!(
                "Message not delivered. @{} already has this route request. You’ll be informed when it’s granted or rejected, and you can retry then.",
                r.owner.agent
            ));
        }
        let source = r.destination.display_source();
        let body = if matches!(
            r.destination,
            RouteRequestDestination::Peer { prior: Some(_), .. }
        ) {
            format!(
                "You already assigned my local route to {source}. I’m requesting its reciprocal assignment. My message was not delivered:\n\n{attempted}"
            )
        } else {
            format!(
                "I’d like a route to {}. Approve with route assign(request={}, purpose=…), or reject with route reject(request={}). My message was not delivered:\n\n{}",
                source, r.id, r.id, attempted
            )
        };
        self.publish_request_receipt(&r, false, body, &r.worker.agent, call)
    }
    pub(in crate::harness) fn request_for_control(
        &self,
        owner: &RouteMember,
        worker_required: bool,
        id: tau_proto::ObservationId,
    ) -> Result<RouteRequest, &'static str> {
        let r = self
            .asked_route(&owner.agent, id)
            .filter(|r| &r.owner == owner)
            .ok_or("unknown route request")?;
        if self.request_decided(&r) {
            return Err("route request already decided");
        }
        if worker_required
            && !self
                .peer_member(&r.worker.agent)
                .is_some_and(|(m, _)| m == r.worker)
        {
            return Err("original worker unavailable");
        }
        Ok(r)
    }
}
impl Harness {
    pub(in crate::harness) fn route_receipt_is_current(
        &mut self,
        m: &tau_proto::AgentMessageReceived,
    ) -> bool {
        let Some(receipt) = m.route_request.as_deref() else {
            return true;
        };
        if self.ui_runtime.shutdown_requested
            || self.session_runtime.shutdown_published
            || !self.agent_runtime.agent_registry.roster_valid
        {
            return false;
        }
        match receipt {
            RouteRequestReceipt::Requested { request: r } => {
                self.main_agent_id() == Some(&r.owner.agent) && self.request_admissible(r)
            }
            RouteRequestReceipt::PeerDecision {
                request,
                owner,
                worker,
                grant,
                ..
            } => self.asked_route(&owner.agent, *request).is_some_and(|r| {
                r.owner == *owner
                    && r.worker == *worker
                    && !self.request_decided(&r)
                    && self.origin_key(&r).is_some_and(|k| k.grant == *grant)
            }),
            RouteRequestReceipt::Decided {
                request,
                owner,
                worker,
                granted,
            } => {
                let Some(r) = self.asked_route(&owner.agent, *request) else {
                    return false;
                };
                self.main_agent_id() == Some(&owner.agent)
                    && self.main_agent_is_eligible(&owner.agent)
                    && self
                        .peer_member(&owner.agent)
                        .is_some_and(|p| p.0 == *owner)
                    && self
                        .peer_member(&worker.agent)
                        .is_some_and(|p| p.0 == *worker)
                    && r.owner == *owner
                    && r.worker == *worker
                    && !self.request_decided(&r)
                    && self
                        .forwardings()
                        .find(|f| f.assignment.request == Some(*request))
                        .map(|f| f.assignment.generation)
                        == *granted
            }
        }
    }
}
impl Harness {
    pub(super) fn pending_request_for_assignment(
        &mut self,
        owner: &RouteMember,
        source: Option<&str>,
        target: Option<&str>,
    ) -> Option<RouteRequest> {
        let target = AgentId::parse_reference(target?).ok()?;
        let source = source?;
        let selected: Vec<_> = self
            .session_runtime
            .agent_store
            .agent(owner.agent.as_str())?
            .route_requests()
            .filter(|r| {
                r.owner == *owner
                    && r.worker.agent == target
                    && r.destination.display_source() == source
                    && !self.request_decided(r)
            })
            .cloned()
            .collect();
        selected.into_iter().find(|r| self.request_admissible(r))
    }
}

impl Harness {
    pub(in crate::harness) fn request_admissible(&mut self, r: &RouteRequest) -> bool {
        match &r.destination {
            RouteRequestDestination::Native { .. } => self.native_request_is_current(r),
            RouteRequestDestination::Peer { .. } => self.peer_request_admissible(r),
        }
    }
    pub(in crate::harness) fn worker_route_decision(
        &self,
        r: &RouteRequest,
    ) -> Option<Option<tau_proto::ObservationId>> {
        self.session_runtime
            .agent_store
            .agent(r.worker.agent.as_str())?
            .route_request_decision(r.id)
    }
    pub(in crate::harness) fn reconcile_peer_route(
        &mut self,
        r: &RouteRequest,
    ) -> Result<(), &'static str> {
        use tau_proto::peer_route::RoutePhase;
        if let RouteRequestDestination::Peer {
            parent: Some(key), ..
        } = &r.destination
        {
            self.nudge_route((**key).clone(), RoutePhase::Decision)
        } else {
            let key = self
                .origin_key(r)
                .ok_or("original peer grant unavailable")?;
            self.nudge_route(key, RoutePhase::Request)
        }
    }
}
