//! Incremental cold transcript compression between runtime events.

use super::*;

const QUIET: Duration = Duration::from_secs(3600);
const POLL: Duration = Duration::from_secs(60);

/// Cheap monotonic observations keyed by load incarnation, not file age.
/// No work item owns a payload or survives as authority to install one.
pub(super) struct Sweep {
    /// Next opportunity, subordinate to event ingress and runtime deadlines.
    pub(super) next: Instant,
    /// One pass over the loaded runtimes, including idle selected windows.
    pending: VecDeque<AgentId>,
    /// Last quiescent observation for each loaded runtime.
    clocks: HashMap<AgentId, Clock>,
}

struct Clock {
    /// Reloads always get a fresh grace period.
    incarnation: u64,
    /// Even an entire turn between scans changes this sequence.
    seq: tau_core::PersistedAgentEventSeq,
    /// First observation without queued, running or recovering work.
    since: Instant,
    /// Next node to inspect after the grace period.
    cursor: usize,
}

impl Sweep {
    pub(super) fn new() -> Self {
        Self {
            next: Instant::now() + POLL,
            pending: VecDeque::new(),
            clocks: HashMap::new(),
        }
    }
}

impl Harness {
    pub(super) fn maintain_idle_transcripts(&mut self, now: Instant) {
        let sweep = &mut self.runtime_io.transcripts;
        if sweep.pending.is_empty() {
            let agents = &self.agent_runtime.agent_registry.agents;
            sweep.clocks.retain(|cid, _| agents.contains_key(cid));
            sweep.pending.extend(agents.keys().cloned());
        }
        // Visit at most a handful of clocks and one codec slice per wake.
        for _ in 0..16 {
            let Some(cid) = self.runtime_io.transcripts.pending.pop_front() else {
                break;
            };
            let Some((id, incarnation, seq)) = self.idle_transcript(&cid) else {
                self.runtime_io.transcripts.clocks.remove(&cid);
                continue;
            };
            let sweep = &mut self.runtime_io.transcripts;
            let fresh = || Clock {
                incarnation,
                seq,
                since: now,
                cursor: 0,
            };
            let clock = sweep.clocks.entry(cid.clone()).or_insert_with(fresh);
            if clock.incarnation != incarnation || clock.seq != seq {
                *clock = fresh();
            }
            if now.duration_since(clock.since) < QUIET {
                continue;
            }
            if let Some(cursor) = self.session_runtime.agent_store.pack_idle_slice(
                &id,
                clock.cursor,
                crate::prompt::tool_results_contain_payload_envelope_provenance_projection,
            ) {
                clock.cursor = cursor;
                sweep.pending.push_back(cid);
            } else {
                // A read-only consumer may have restored a vector without
                // appending any events. Revisit once per idle interval.
                *clock = fresh();
            }
            break;
        }
        let sweep = &mut self.runtime_io.transcripts;
        sweep.next = now
            + if sweep.pending.is_empty() {
                POLL
            } else {
                Duration::from_millis(10)
            };
    }

    fn idle_transcript(
        &self,
        cid: &AgentId,
    ) -> Option<(AgentId, u64, tau_core::PersistedAgentEventSeq)> {
        let agent = self.agent_runtime.agent_registry.agents.get(cid)?;
        let id = agent.identity.agent_id.as_ref()?;
        if agent.dispatch.terminating
            || agent.dispatch.discovery_fold_pending
            || agent.dispatch.restored_tool_output_debt
            || agent.dispatch.inline_compaction.is_some()
            || self.agent_has_accepted_work(cid, id)
        {
            return None;
        }
        let tree = self.session_runtime.agent_store.agent(id.as_str())?;
        Some((
            id.clone(),
            agent.identity.runtime_incarnation,
            tree.next_event_seq(),
        ))
    }
}
