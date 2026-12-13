//! Identify a requestable exact resource without invoking its bridge. Live
//! producer registration, the ordinary main's grant and worker policy all
//! participate; a locator alone proves nothing.
use super::*;

impl Harness {
    pub(in crate::harness) fn native_draft_is_current(
        &mut self,
        source: &ConnectionId,
        handle: ObservationId,
        actor: &AgentId,
    ) -> bool {
        let Some(offer) = self.lookup_offer(source, handle) else {
            return false;
        };
        let Some(action) = offer
            .destination
            .actions
            .iter()
            .find(|a| a.name == "message")
        else {
            return false;
        };
        !self.ui_runtime.shutdown_requested
            && !self.session_runtime.shutdown_published
            && self.agent_runtime.agent_registry.roster_valid
            && self
                .native_draft_parties(source, actor, &offer, action)
                .is_some()
    }

    pub(super) fn native_draft_parties(
        &mut self,
        source: &ConnectionId,
        actor: &AgentId,
        offer: &Offer,
        action: &RouteAction,
    ) -> Option<(RouteMember, RouteMember)> {
        let resource = &offer.destination.resource;
        if action.name != "message"
            || !offer.destination.requestable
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
