//! Stable, bounded receiver-owned rules over one authenticated remote sender.

use tau_proto::peer_lane::{PeerLane, PeerLaneAuthority, PeerSessionRule, SessionPeerLaneChanged};

use super::{SessionMembership, SessionStoreError};

impl SessionMembership {
    /// Current narrow peer assignments, independent of branch and compaction.
    pub fn peer_lanes(&self) -> &[PeerLane] {
        &self.peer_lanes
    }

    /// Revalidate the local offer and actor on append and cold replay.
    pub(super) fn validate_peer_lane(
        &self,
        change: &SessionPeerLaneChanged,
    ) -> Result<(), SessionStoreError> {
        let lane = change.lane();
        let old = self.peer_lanes.iter().find(|l| l.same_key(lane));
        let grant = self
            .peer_consents
            .iter()
            .find(|c| c.local.peer.session == lane.peer);
        let valid = match change {
            SessionPeerLaneChanged::Assign(_) => {
                let valid_authority = match &lane.authority {
                    PeerLaneAuthority::Session { session_rule } => match session_rule {
                        PeerSessionRule::Deny => lane.assignment.target == lane.assignment.issuer,
                        PeerSessionRule::Forward {
                            remote_main,
                            connection,
                        } => match connection {
                            None => grant.is_none(),
                            Some((local, remote)) => grant.is_some_and(|c| {
                                c.local.peer.main == *remote_main
                                    && c.local.owner.main == lane.assignment.issuer
                                    && c.local.generation == *local
                                    && c.accepted.is_none_or(|id| id == *remote)
                            }),
                        },
                    },
                    PeerLaneAuthority::Denied { .. } => true,
                    PeerLaneAuthority::Connected {
                        local_grant,
                        remote_grant,
                        ..
                    } => grant.is_some_and(|c| {
                        c.local.generation == *local_grant
                            && c.local.owner.main == lane.assignment.issuer
                            && c.accepted.is_none_or(|id| id == *remote_grant)
                    }),
                    PeerLaneAuthority::Independent {
                        remote_main,
                        source,
                    } => {
                        remote_main.agent != source.agent
                            || (remote_main == source
                                && grant.is_none()
                                && lane.assignment.request.is_none())
                    }
                };
                valid_authority
                    && self.main_agent_id.as_ref() == Some(&lane.assignment.issuer.agent)
                    && (lane.assignment.target.agent != lane.assignment.issuer.agent
                        || (lane.denied() && lane.assignment.target == lane.assignment.issuer))
                    && !self
                        .peer_lanes
                        .iter()
                        .any(|other| lane.conflicts_with(other))
                    && (old.is_some() || self.peer_lanes.len() < 256)
            }
            SessionPeerLaneChanged::Clear(_) => old == Some(lane),
        };
        if !valid || self.session_id != lane.session || lane.peer == lane.session {
            return Err(SessionStoreError::InvalidEvent {
                message: "peer lane does not belong to the exact local session grant".into(),
            });
        }
        Ok(())
    }

    /// Fold one validated change without issuing an external operation.
    pub(super) fn apply_peer_lane(&mut self, change: &SessionPeerLaneChanged) {
        let lane = change.lane();
        self.peer_lanes.retain(|l| !l.same_key(lane));
        if matches!(change, SessionPeerLaneChanged::Assign(_)) {
            self.peer_lanes.push(lane.clone());
        }
    }
}
