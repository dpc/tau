//! Read-only endpoint discovery and independent landing selection. The
//! socket is not the authority for a new receive: publication still requires
//! the actual sender's matching live callback.

use std::time::Instant;

use tau_proto::peer_consent::PeerConsentSnapshot;
use tau_proto::peer_lane::{PeerLaneOperation, PeerLaneQuery};

use super::Harness;

impl Harness {
    /// Add a member or landing only when the two reported consents match
    /// the current local decision. Never create or load a worker on lookup.
    pub(super) fn answer_lane_query(
        &mut self,
        snapshot: &mut PeerConsentSnapshot,
        query: &PeerLaneQuery,
    ) {
        let Some(local) = &snapshot.consent else {
            return;
        };
        if !local.matches_remote(&query.grant) {
            return;
        }
        match &query.operation {
            PeerLaneOperation::RequestMember { .. } => {}
            PeerLaneOperation::Member(id) => {
                snapshot.member = self.peer_member(id).map(|(m, _)| m);
            }
            PeerLaneOperation::Select(actor) => {
                snapshot.selection = self.select_peer_lane(&query.grant, actor);
                if snapshot.selection.is_none()
                    && self.peer_lanes().iter().any(|lane| {
                        lane.peer == query.grant.local.owner.session
                            && lane.source.agent == actor.agent
                    })
                    && self
                        .peer_messaging
                        .last_inactive_notice
                        .is_none_or(|t| t.elapsed().as_secs() >= 30)
                {
                    self.peer_messaging.last_inactive_notice = Some(Instant::now());
                    self.emit_info_important("A connected peer lane is inactive. Inspect the local route assignment and the loaded worker; no input was redirected.");
                }
            }
        }
    }
}
