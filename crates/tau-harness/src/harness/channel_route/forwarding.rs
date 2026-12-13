//! The local assignment view shared by list, assignment results, and receipt
//! recovery.
use super::*;

#[derive(Clone)]
pub(in crate::harness) struct Forwarding {
    /// Operator-facing source, never a dispatch capability.
    pub source: String,
    /// Locally authorized delegate and explanation.
    pub assignment: RouteAssignment,
    /// Active native selector for a provider-owned handoff, when applicable.
    worker: Option<String>,
    /// A negative peer rule grants no authority.
    pub(super) denied: bool,
}

impl Forwarding {
    /// Present a native assignment with a copyable tool address.
    pub(in crate::harness) fn new(source: &RouteLocator, assignment: &RouteAssignment) -> Self {
        Self {
            source: source.message_address(),
            assignment: assignment.clone(),
            worker: None,
            denied: false,
        }
    }

    pub(in crate::harness) fn peer(l: &tau_proto::peer_lane::PeerLane) -> Self {
        Self {
            source: match l.actor() {
                Some(actor) => format!("&{}/@{actor}", l.peer),
                None => format!("&{}", l.peer),
            },
            assignment: l.assignment.clone(),
            worker: None,
            denied: l.denied(),
        }
    }

    pub(super) fn native(b: &HandoffBinding, purpose: &RoutePurpose) -> Self {
        Self {
            source: b.slot.resource.locator.message_address(),
            assignment: RouteAssignment {
                current: None,
                request: None,
                generation: b.generation,
                issuer: b.issuer.member.clone(),
                target: b.target.member.clone(),
                purpose: Some(purpose.clone()),
            },
            worker: Some(b.selector()),
            denied: false,
        }
    }

    /// Provider-owned handoffs and peer denials have no Tau delivery pin.
    pub(super) fn counts_ingress(&self) -> bool {
        self.worker.is_none() && !self.denied
    }

    /// Name the exact worker selector when the native provider exposes one.
    pub(super) fn notice_source(&self) -> String {
        match &self.worker {
            Some(w) => format!("{} (worker selector: {w})", self.source),
            None => self.source.clone(),
        }
    }

    pub(in crate::harness) fn row(&self) -> serde_json::Value {
        let a = &self.assignment;
        let mut row = serde_json::json!({"source":self.source,"target":a.target.agent,"generation":a.generation,"purpose":a.purpose});
        if let Some(seq) = a.current {
            row["current"] = seq.to_string().into();
        }
        if self.denied || a.denies_inbound() {
            row["operation"] = "deny".into();
            if a.denies_inbound() {
                row["direction"] = "inbound".into();
                row["target"] = serde_json::Value::Null;
            }
        }
        if let Some(w) = &self.worker {
            row["worker"] = w.clone().into();
        }
        row
    }
}

impl Harness {
    pub(super) fn forwardings(&self) -> impl Iterator<Item = Forwarding> + '_ {
        let stable = self
            .stable_routes()
            .iter()
            .filter_map(|r| Some(Forwarding::new(&r.locator, r.assignment.as_ref()?)));
        let peers = self.peer_lanes().iter().map(Forwarding::peer);
        let native = self
            .extensions
            .channel_routes
            .catalogs
            .values()
            .flat_map(|c| {
                let live = c.live.values().map(|(loc, a)| Forwarding::new(loc, a));
                live.chain(
                    c.handoffs
                        .values()
                        .filter_map(|s| s.binding.as_ref().map(|(b, p)| Forwarding::native(b, p))),
                )
            });
        stable.chain(peers).chain(native)
    }
}
