//! Track route changes and explicit copies independently of delivery order.
use tau_proto::ObservationId;
use tau_proto::peer_consent::PeerDecision;
use tau_proto::peer_lane::SessionPeerLaneChanged;

use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Action {
    Forward,
    Added,
    Changed,
    Removed,
}

#[derive(Clone)]
pub(super) struct Note {
    /// Exact grant, including the former explanation for a removal.
    pub route: Forwarding,
    /// Direction of this change from the recipient's perspective.
    pub action: Action,
    /// Live scopes need a retry record because they have no journal.
    pub live: bool,
}

impl Note {
    pub(super) fn id(&self) -> ObservationId {
        let id = self.route.assignment.generation;
        if self.action == Action::Removed {
            removal_id(id)
        } else {
            id
        }
    }

    pub(super) fn removed(route: Forwarding, live: bool) -> Self {
        Self {
            route,
            action: Action::Removed,
            live,
        }
    }
}

// A generation is random and can be retired only once. Use a fixed-point-free
// permutation to distinguish that receipt without recording a second nonce.
fn removal_id(id: ObservationId) -> ObservationId {
    let mut bytes = *id.as_bytes();
    bytes[0] ^= 0x80;
    ObservationId::from_bytes(bytes)
}

/// Match the policy key, not the printable alias. A clear or a peer revoke
/// ends the previous assignment just as a replacement does.
fn next_on_key<'a>(key: &Event, event: &'a Event) -> Option<Option<&'a RouteAssignment>> {
    match (key, event) {
        (Event::SessionChannelRouteChanged(a), Event::SessionChannelRouteChanged(b))
            if a.instance == b.instance && a.scope == b.scope =>
        {
            Some(b.assignment.as_ref())
        }
        (Event::SessionPeerLaneChanged(a), Event::SessionPeerLaneChanged(b))
            if a.lane().same_key(b.lane()) =>
        {
            Some(match b.as_ref() {
                SessionPeerLaneChanged::Assign(l) => Some(&l.assignment),
                SessionPeerLaneChanged::Clear(_) => None,
            })
        }
        (Event::SessionPeerLaneChanged(a), Event::SessionPeerConsentChanged(b))
            if b.decision == PeerDecision::Revoke
                && !a.lane().denied()
                && a.lane().peer == b.offer.peer.session =>
        {
            Some(None)
        }
        _ => None,
    }
}

impl Harness {
    /// Explicit retry only. A stale grant cannot be replayed as an addition,
    /// and a same-target edit never creates a separate removal receipt.
    pub(super) fn retry_note(&self, id: &str, owner: &RouteMember) -> Option<Note> {
        let active = self
            .forwardings()
            .find(|f| f.assignment.generation.to_string() == id && &f.assignment.issuer == owner);
        if let Some(n) = self
            .extensions
            .channel_routes
            .failed_live_notes
            .iter()
            .find(|n| {
                n.id().to_string() == id
                    && &n.route.assignment.issuer == owner
                    && (n.action == Action::Removed || active.is_some())
            })
        {
            return Some(n.clone());
        }
        let events = self
            .session_runtime
            .store
            .loaded_session_events(&self.session_runtime.current_session_id);
        let mut prior_events = events.clone().rev();
        while let Some(r) = prior_events.next() {
            let Some(Some(a)) = next_on_key(&r.event, &r.event) else {
                continue;
            };
            if &a.issuer != owner {
                continue;
            }
            if a.generation.to_string() == id {
                let prior = prior_events
                    .find_map(|p| next_on_key(&r.event, &p.event))
                    .flatten();
                let changed = prior.is_some_and(|p| p.target == a.target);
                return Some(Note {
                    route: active?,
                    action: if changed {
                        Action::Changed
                    } else {
                        Action::Added
                    },
                    live: false,
                });
            }
            if removal_id(a.generation).to_string() == id {
                let next = events
                    .skip_while(|p| p.seq.get() <= r.seq.get())
                    .find_map(|p| next_on_key(&r.event, &p.event))?;
                if next.is_some_and(|n| n.target == a.target) {
                    return None;
                }
                let route = match &r.event {
                    Event::SessionChannelRouteChanged(c) => Forwarding::new(&c.locator, a),
                    Event::SessionPeerLaneChanged(c) => Forwarding::peer(c.lane()),
                    _ => unreachable!(),
                };
                return Some(Note::removed(route, false));
            }
        }
        active.map(|route| Note {
            route,
            action: Action::Added,
            live: true,
        })
    }
}
