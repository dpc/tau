//! Run-local observations, never replayed or used for authorization.
use std::collections::HashSet;

use tau_proto::ObservationId;

use super::*;

const WINDOW: usize = 60;

/// One second of observed ingress, tagged to expire without a timer.
#[derive(Clone, Copy, Default)]
struct Bucket {
    /// Monotonic second since observation started.
    second: u64,
    /// Hits in that second.
    hits: u64,
}

struct Counter {
    /// Start of this generation or session resume, whichever is later.
    since: Instant,
    /// Cumulative fresh commits.
    total: u64,
    /// Last fresh commit, independent of the rolling window.
    last: Option<Instant>,
    /// Current and previous 59 one-second intervals.
    recent: [Bucket; WINDOW],
}

impl Counter {
    fn new(since: Instant) -> Self {
        Self {
            since,
            total: 0,
            last: None,
            recent: [Bucket::default(); WINDOW],
        }
    }

    fn hit(&mut self, now: Instant) {
        self.total = self.total.saturating_add(1);
        self.last = Some(now);
        let second = now.duration_since(self.since).as_secs();
        let bucket = &mut self.recent[(second % WINDOW as u64) as usize];
        if bucket.second != second {
            *bucket = Bucket { second, hits: 0 };
        }
        bucket.hits = bucket.hits.saturating_add(1);
    }

    fn snapshot(&self, now: Instant) -> serde_json::Value {
        let elapsed = now.duration_since(self.since).as_secs();
        let recent = self
            .recent
            .iter()
            .filter(|b| elapsed.saturating_sub(b.second) < WINDOW as u64)
            .fold(0u64, |n, b| n.saturating_add(b.hits));
        serde_json::json!({"observed_secs":elapsed, "hits":self.total,"hits_last_minute":recent,
            "last_hit_secs_ago":self.last.map(|t| now.duration_since(t).as_secs())})
    }
}

/// Counters for at most one snapshot of the route table.
pub(super) struct Stats {
    /// Observation epoch for restored generations.
    start: Instant,
    /// Reconciled with current policy at each insertion, never keyed by sender
    /// text.
    counters: HashMap<ObservationId, Counter>,
}

impl Default for Stats {
    fn default() -> Self {
        Self {
            start: Instant::now(),
            counters: HashMap::new(),
        }
    }
}

impl Stats {
    pub(super) fn snapshot(&self, generation: ObservationId, now: Instant) -> serde_json::Value {
        self.counters.get(&generation).map_or_else(
            || Counter::new(self.start).snapshot(now),
            |c| c.snapshot(now),
        )
    }
}

impl Harness {
    /// Start observing when the new assignment commits, before notice delivery.
    pub(super) fn start_route_counter(&mut self, generation: ObservationId) {
        self.route_counter(generation, Some(Instant::now()));
    }

    /// Count a fresh filter decision or attribute a committed receive to its
    /// original selection.
    pub(in crate::harness) fn record_route_hit(&mut self, generation: ObservationId) {
        if let Some(counter) = self.route_counter(generation, None) {
            counter.hit(Instant::now());
        }
    }

    // Restored assignments join lazily on first traffic. Prune on insertion
    // so a late commit under a retired pin cannot recreate a row, and live
    // assignment churn cannot accumulate stale counters.
    fn route_counter(
        &mut self,
        generation: ObservationId,
        since: Option<Instant>,
    ) -> Option<&mut Counter> {
        self.extensions
            .channel_routes
            .bind(self.session_runtime.current_session_generation);
        if !self
            .extensions
            .channel_routes
            .stats
            .counters
            .contains_key(&generation)
        {
            let active: HashSet<_> = self
                .forwardings()
                .filter(Forwarding::counts_ingress)
                .map(|f| f.assignment.generation)
                .collect();
            let stats = &mut self.extensions.channel_routes.stats;
            stats.counters.retain(|id, _| active.contains(id));
            if !active.contains(&generation) {
                return None;
            }
            stats
                .counters
                .insert(generation, Counter::new(since.unwrap_or(stats.start)));
        }
        self.extensions
            .channel_routes
            .stats
            .counters
            .get_mut(&generation)
    }
}
