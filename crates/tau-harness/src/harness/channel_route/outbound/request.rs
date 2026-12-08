//! Identify a requestable exact resource without invoking its bridge. Live
//! producer registration, the ordinary main's grant and worker policy all
//! participate; an opaque address or locator alone proves nothing.
use super::*;

impl Harness {
    pub(in crate::harness) fn native_request_is_current(&mut self, request: &RouteRequest) -> bool {
        let RouteRequestDestination::Native { resource, offer } = &request.destination else {
            return false;
        };
        let candidate = self
            .extensions
            .channel_routes
            .catalogs
            .iter()
            .find_map(|(source, cat)| {
                let o = cat.outbound.get(offer)?;
                (o.destination.resource == *resource
                    && cat.resources.get(&resource.locator) == Some(resource))
                .then(|| (source.clone(), o.clone()))
            });
        let Some((source, o)) = candidate else {
            return false;
        };
        let Some(action) = o.destination.actions.iter().find(|a| a.name == "message") else {
            return false;
        };
        self.native_request_parties(&source, &request.worker.agent, &o, action)
            .is_some_and(|(main, worker)| main == request.owner && worker == request.worker)
    }

    pub(super) fn native_request_parties(
        &mut self,
        source: &ConnectionId,
        actor: &AgentId,
        offer: &Offer,
        action: &RouteAction,
    ) -> Option<(RouteMember, RouteMember)> {
        let resource = &offer.destination.resource;
        if action.name != "message"
            || !offer.destination.requestable
            || offer.destination.reply.is_some()
            || actor == &resource.ordinary
            || self.main_agent_id() != Some(&resource.ordinary)
            || !self.main_agent_is_eligible(&resource.ordinary)
            || !self.tool_identity_is_authorized(&action.backing, Some(actor))
        {
            return None;
        }
        let catalog = self.extensions.channel_routes.catalogs.get(source)?;
        if catalog.resources.get(&resource.locator) != Some(resource)
            || catalog
                .outbound
                .values()
                .filter(|o| {
                    o.destination.requestable && o.destination.resource.locator == resource.locator
                })
                .take(2)
                .count()
                != 1
        {
            return None;
        }
        let main = self
            .outbound_grant(source, &resource.ordinary, offer, action)?
            .actor;
        let worker = self.route_endpoint(actor)?;
        let instance = self.extensions.entries.get(source)?.name.clone();
        matches!(self.select_fresh_channel(source,&instance,resource),ChannelRouteOutcome::Ordinary { endpoint,.. } if endpoint == main).then_some((main.member,worker.member))
    }
}
