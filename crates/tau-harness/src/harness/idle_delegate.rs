//! Runtime-only retirement authority for completed parented workers.
//! The clock is a hint: prove reloadability against current history, then
//! recheck the same quiescent observation after yielding to queued ingress.

use super::*;

const POLL: Duration = Duration::from_secs(60);
const STAGGER: Duration = Duration::from_millis(25);

#[derive(Default)]
pub(super) struct Schedule {
    /// One entry per detached worker, removed with the runtime.
    clocks: HashMap<AgentId, Clock>,
    /// Exact wakeups, also bounding continuation work per empty receive.
    due: BTreeSet<(Instant, AgentId)>,
    /// Leave the release lane and normal traffic room to progress.
    stagger: Option<Instant>,
}

pub(super) struct Clock {
    /// Incarnation and durable append cut guard against whole turns between
    /// checks.
    incarnation: u64,
    /// A restored normal finish is proved separately from runtime work status.
    restored: bool,
    /// Next observation or grace expiry.
    due: Instant,
    /// Uninterrupted grace, absent while busy.
    quiet: Option<Instant>,
    /// Checked by the same validator that admits explicit load.
    reloadable: Option<tau_core::PersistedAgentEventSeq>,
}

#[derive(Clone)]
pub(super) struct ProofRequest {
    /// Exact runtime that expired.
    cid: AgentId,
    /// Public journal to validate.
    id: AgentId,
    /// Same-ID replacements cannot inherit authority.
    incarnation: u64,
    /// Activity while the reader was running invalidates the proof.
    quiet: Instant,
}

impl Schedule {
    /// Do not add a busy poll interval to the first grace after startup.
    pub(super) fn startup_complete(&mut self) {
        let now = Instant::now();
        for (cid, clock) in &mut self.clocks {
            if clock.restored && clock.quiet.is_none() {
                self.due.remove(&(clock.due, cid.clone()));
                clock.due = now;
                self.due.insert((clock.due, cid.clone()));
            }
        }
    }

    pub(super) fn next(&self) -> Option<Instant> {
        let due = self.due.first()?.0;
        Some(self.stagger.map_or(due, |s| s.max(due)))
    }

    pub(super) fn remove(&mut self, cid: &AgentId) -> Option<Clock> {
        let clock = self.clocks.remove(cid)?;
        self.due.remove(&(clock.due, cid.clone()));
        Some(clock)
    }

    fn insert(&mut self, cid: AgentId, clock: Clock) {
        self.remove(&cid);
        self.due.insert((clock.due, cid.clone()));
        self.clocks.insert(cid, clock);
    }

    /// Once a live turn starts, require its own normal completion.
    pub(super) fn started_turn(&mut self, cid: &AgentId) {
        if let Some(clock) = self.clocks.get_mut(cid) {
            clock.restored = false;
        }
    }

    /// A session-wide hold interrupts every tracked grace period, even
    /// when the owner releases it before the next sweep.
    pub(super) fn interrupt_all(&mut self) {
        let now = Instant::now();
        for (cid, clock) in &mut self.clocks {
            self.due.remove(&(clock.due, cid.clone()));
            clock.quiet = None;
            clock.reloadable = None;
            clock.due = now;
            self.due.insert((now, cid.clone()));
        }
    }

    /// In particular a short-lived timer can start and stop between sweeps.
    pub(super) fn reset(&mut self, cid: &AgentId) {
        if let Some(mut clock) = self.remove(cid) {
            clock.quiet = None;
            clock.reloadable = None;
            clock.due = Instant::now();
            self.insert(cid.clone(), clock);
        }
    }
}

/// Interaction admission precedes prompt dispatch. A queued human prompt
/// may be journaled only as steering, not as a new submitted prompt.
pub(super) fn human_adoption(event: &Event) -> bool {
    match event {
        Event::AgentUserInteractionRecorded(_) => true,
        Event::AgentPromptSubmitted(p) => {
            p.submission_source == tau_proto::PromptSubmissionSource::HumanUi
                && !p.message_class.is_internal()
        }
        Event::AgentPromptSteered(p) => {
            p.submission_source == tau_proto::PromptSubmissionSource::HumanUi
                && !p.message_class.is_internal()
        }
        _ => false,
    }
}

impl Harness {
    /// Preserve the exemption even if selection precedes the first clock.
    pub(super) fn preserve_delegate(&mut self, id: &AgentId) {
        let registry = &mut self.agent_runtime.agent_registry;
        if let Some(cid) = registry.agent_routes.get(id)
            && let Some(agent) = registry.agents.get_mut(cid)
        {
            agent.identity.preserve_runtime = true;
            self.runtime_io.delegates.remove(cid);
        }
    }

    /// Startup already classified the detached owner. Check the pinned
    /// borrowed history here; full load preflight runs only at expiry.
    pub(super) fn restored_delegate_finished(&self, id: &AgentId) -> bool {
        let store = &self.session_runtime.agent_store;
        let Some(tree) = store.agent(id.as_str()) else {
            return false;
        };
        let Ok(records) = store.agent_event_history(id.as_str()) else {
            return false;
        };
        matches!(records.first().map(|r| &r.event), Some(Event::AgentStarted(start)) if start.parent_agent.is_some())
            && Self::settled_worker_history(tree, records.iter())
    }

    /// Do not count passive discovery and metadata refresh as worker activity.
    pub(super) fn observe_delegate_work(&mut self, event: &Event) {
        if human_adoption(event)
            && let Some(id) = self.agent_id_for_event(event)
        {
            self.preserve_delegate(&id);
            return;
        }
        if self.runtime_io.delegates.clocks.is_empty()
            || matches!(
                event,
                Event::AgentMetadataSet(_)
                    | Event::AgentMetadataUnset(_)
                    | Event::AgentInitializationContextSet(_)
                    | Event::AgentDisplayNameSet(_)
            )
        {
            return;
        }
        if let Some(id) = self.agent_id_for_event(event)
            && let Some(cid) = self.agent_runtime.agent_registry.agent_routes.get(&id)
        {
            if matches!(event, Event::AgentOuterTurnStarted(_)) {
                self.runtime_io.delegates.started_turn(cid);
            }
            self.runtime_io.delegates.reset(cid);
        }
    }

    pub(super) fn track_delegate(&mut self, cid: &AgentId, restored: bool) {
        if self
            .config
            .accepted_harness_settings
            .agent_idle_unload()
            .is_none()
        {
            return;
        }
        let agent = &self.agent_runtime.agent_registry.agents[cid];
        if agent.identity.persistence.is_ephemeral() || agent.identity.preserve_runtime {
            return;
        }
        self.runtime_io.delegates.insert(
            cid.clone(),
            Clock {
                incarnation: agent.identity.runtime_incarnation,
                restored,
                due: Instant::now(),
                quiet: None,
                reloadable: None,
            },
        );
    }

    /// Inspect one worker at an empty receive cut, never reserve from the
    /// history-reader callback. Traffic during prefetch wins.
    pub(super) fn maintain_idle_delegates(&mut self, now: Instant) {
        let Some(delay) = self.config.accepted_harness_settings.agent_idle_unload() else {
            self.runtime_io.delegates = Schedule::default();
            return;
        };
        if self
            .runtime_io
            .delegates
            .next()
            .is_none_or(|next| now < next)
        {
            return;
        }
        let cid = self
            .runtime_io
            .delegates
            .due
            .first()
            .expect("due")
            .1
            .clone();
        let mut clock = self.runtime_io.delegates.remove(&cid).expect("scheduled");
        let Some(agent) = self
            .agent_runtime
            .agent_registry
            .agents
            .get(&cid)
            .filter(|a| a.identity.runtime_incarnation == clock.incarnation)
        else {
            return;
        };
        let Some(id) = agent.identity.agent_id.clone() else {
            return;
        };
        let Some(expiry) = now.checked_add(delay) else {
            return;
        };
        let ready = self.delegate_quiescent(&cid, &id, clock.restored);
        let seq = self
            .session_runtime
            .agent_store
            .agent(id.as_str())
            .map(|t| t.next_event_seq());
        clock.due = now + POLL.min(delay);
        if let Some(seq) = seq.filter(|_| ready) {
            if clock.quiet.is_none() {
                clock.quiet = Some(expiry);
                clock.reloadable = None;
            }
            let quiet = clock.quiet.expect("armed");
            if quiet <= now {
                self.runtime_io.delegates.stagger = Some(now + STAGGER);
                if self.retirement_pending() || self.delegate_history_pending() {
                    clock.due = now + STAGGER;
                } else if clock.reloadable == Some(seq) {
                    // A rejected publication must pass a fresh grace and proof.
                    clock.quiet = None;
                    clock.reloadable = None;
                    clock.due = expiry;
                    self.runtime_io.delegates.insert(cid, clock);
                    self.reserve_saved_unload(
                        self.session_runtime.current_session_id.clone(),
                        id,
                        operator_agent_unload::Origin::Idle,
                    );
                    return;
                } else {
                    let request = ProofRequest {
                        cid: cid.clone(),
                        id: id.clone(),
                        quiet,
                        incarnation: clock.incarnation,
                    };
                    clock.due = expiry;
                    self.runtime_io.delegates.insert(cid, clock);
                    if !self.defer_owned_history_operation(
                        None,
                        vec![id],
                        history_runtime::HistoryOperation::Delegate(request.clone()),
                    ) {
                        self.verify_idle_delegate(request);
                    }
                    return;
                }
            } else {
                clock.due = clock.due.min(quiet);
            }
        } else {
            clock.quiet = None;
            clock.reloadable = None;
        }
        self.runtime_io.delegates.insert(cid, clock);
    }

    pub(super) fn verify_idle_delegate(&mut self, request: ProofRequest) {
        let Some(mut clock) = self.runtime_io.delegates.remove(&request.cid) else {
            return;
        };
        if clock.incarnation == request.incarnation && clock.quiet == Some(request.quiet) {
            if self.validate_saved_delegate(&request.id).is_ok() {
                clock.reloadable = self
                    .session_runtime
                    .agent_store
                    .agent(request.id.as_str())
                    .map(|t| t.next_event_seq());
                clock.due = Instant::now();
            } else {
                tracing::debug!(target:"tau_harness", "skipping idle delegate without settled history");
            }
        }
        self.runtime_io.delegates.insert(request.cid, clock);
    }

    fn delegate_quiescent(&self, cid: &AgentId, id: &AgentId, restored: bool) -> bool {
        use tau_proto::AgentWorkStatusPhase::{Done, Unreported};
        let registry = &self.agent_runtime.agent_registry;
        let agent = &registry.agents[cid];
        let store = &self.session_runtime.agent_store;
        if self.ui_runtime.shutdown_requested
            || self.session_runtime.shutdown_published
            || !self.session_runtime.turn_state.is_idle()
            || !registry.roster_valid
            || !registry.roster_durable_ever_loaded.contains(id)
            || !registry.session_loaded.contains(id)
            || self.is_main_agent_load(id)
            || registry.navigation_modes.get(id)
                != Some(&tau_proto::AgentNavigationMode::ActiveAuto)
            || registry.agent_routes.get(id) != Some(cid)
            || agent.identity.session_id != self.session_runtime.current_session_id
            || !agent.identity.originator.is_user()
            || agent.identity.peer_entrypoint_endpoint
            || agent.identity.bridge_receiver_endpoint
            || agent.dispatch.terminating
            || agent.dispatch.discovery_fold_pending
            || agent.dispatch.restored_tool_output_debt
            || agent.dispatch.inline_compaction.is_some()
            || agent.turn.idle_compaction.is_some()
            || !matches!(agent.turn.work_status.phase(), Done | Unreported)
            || (!restored && !self.exec_owner_done(cid))
            || (restored && self.agent_has_accepted_work(cid, id))
            || store.managed_persistence_lease(id).is_none()
            || self.runtime_io.codemode.has_vm_work(cid)
            || self
                .agent_runtime
                .agent_runtime_indicators
                .values()
                .any(|by_agent| by_agent.contains_key(id))
            || self
                .agent_runtime
                .agent_watch
                .forward
                .get(id.as_str())
                .is_some_and(|set| !set.is_empty())
            || !self.ui_runtime.pending_action_invocations.is_empty()
            || self
                .ui_runtime
                .pending_retry_prompts
                .values()
                .any(|r| &r.target_agent_id == id)
            || self.activity_lease_held()
            || self.owns_channel_route(id)
            || self.has_peer_lane_obligation(id)
            || self
                .main_agent_id()
                .and_then(|main| store.agent(main.as_str()))
                .is_some_and(|t| t.has_worker_review(id))
        {
            return false;
        }
        !registry.agents.iter().any(|(other, child)| {
            if child.identity.parent_agent_id.as_ref() == Some(id) {
                return true;
            }
            let Some(child_id) = &child.identity.agent_id else {
                return false;
            };
            other != cid
                && registry
                    .creator_topology
                    .creator_chain_includes(child_id, id)
                && self.agent_has_accepted_work(other, child_id)
        })
    }
}
