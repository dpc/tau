//! Writer ownership after an explicit, committed membership unload.

mod operator;
mod reload;
mod worker;

use std::sync::Arc;

use operator::OperatorLoad;
pub(super) use reload::ReloadTicket;
use tau_core::PersistenceLease;
use tau_proto::LoadSessionAgentOutcome as LoadOutcome;
use worker::{Job, Outcome, Worker};

use super::interception::RetiredPublication;
use super::*;

const RELEASE_TIMEOUT: Duration = Duration::from_secs(5);
const PENDING_LIMIT: usize = 64;
// An otherwise admissible individual wire event fits when the queue is empty.
const PENDING_BYTES: usize = tau_proto::MAX_PROTOCOL_MESSAGE_BYTES as usize;

/// Writer handoffs for actual retirements and directed historical loads.
#[derive(Default)]
pub(super) struct RetiredAgentStorage {
    /// Last exact generation, including the fence across a cold interval.
    slots: HashMap<AgentId, Slot>,
    /// Agents with outstanding physical or publication work; excludes quiet
    /// cold identities.
    scheduled: BTreeSet<AgentId>,
    /// Resume after the last physical job so a hot writer cannot starve peers.
    last_served: Option<AgentId>,
    /// At most one recover/release operation and its unconsumed result.
    active: Option<(AgentId, Option<PersistenceLease>)>,
    /// Committed operator loads awaiting current discovery.
    discovering: HashMap<AgentId, (tau_proto::AgentInitializationId, OperatorLoad)>,
    /// Lazy off-loop handoff worker.
    worker: Option<Worker>,
    /// Whether a scheduling turn has been requested.
    wake_pending: bool,
    /// Global charge for events retained before canonical admission.
    queued_bytes: usize,
    /// Includes explicit load continuations.
    queued_count: usize,
    /// Recovered but uninstalled exact writers to include in final shutdown on
    /// internal errors.
    uninstalled: Vec<PersistenceLease>,
    /// A lost worker may have opened a generation without handing it back.
    lost_handoff: bool,
}

struct Slot {
    /// Old generation while cold, current exact lease while releasing or
    /// transiently open.
    lease: Option<PersistenceLease>,
    /// Immutable sequence-zero occurrence selected on actual unload.
    creation: Option<tau_proto::ObservationId>,
    /// Cold-start membership permits metadata, but no other late facts.
    retired_here: bool,
    /// Logical phase; the active worker ticket qualifies in-flight
    /// releases/opens.
    phase: Phase,
    /// The charged Load stays at the FIFO head until append, cancellation, or
    /// failure.
    handoff: Option<(
        tau_proto::AgentInitializationId,
        std::sync::Weak<ReloadTicket>,
    )>,
    /// Resolved canonical events and explicit loads in arrival order.
    pending: VecDeque<(usize, Demand)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// The original generation must release even if a reload is already
    /// waiting.
    Original,
    Cold,
    /// A fresh writer prepared for historical work, with no route or
    /// membership.
    Transient,
    /// Release or handoff failed. Keep the exact lease for final shutdown.
    Failed,
    /// Committed explicit loader owns the writer; drain the ordered suffix.
    Adopted,
}

enum Demand {
    Publish(Box<RetiredPublication>),
    Operator(OperatorLoad),
    Load(Reload),
}

struct Reload {
    /// Keep an operator's provisional runtime invisible until membership
    /// commits.
    operator: Option<(OperatorLoad, Box<Agent>)>,
    /// Exact already-created runtime requesting an explicit load.
    cid: AgentId,
    /// A replaced or stopped runtime cannot inherit the prepared writer.
    incarnation: u64,
    /// Original runtime's captured session generation.
    session: SessionGeneration,
    /// Initial metadata and optional start owner from the original request.
    metadata: Vec<tau_proto::AgentInitialMetadata>,
    start: Option<tau_proto::StartOperationId>,
}

impl Harness {
    /// Serialize automatic retirements behind release and explicit reloads.
    pub(super) fn retirement_pending(&self) -> bool {
        let storage = &self.session_runtime.retired_storage;
        storage.active.is_some()
            || !storage.scheduled.is_empty()
            || !self
                .agent_runtime
                .agent_registry
                .pending_operator_unloads
                .is_empty()
    }

    /// A committed reload may still owe publications ordered behind it.
    pub(super) fn has_queued_retired_work(&self, id: &AgentId) -> bool {
        self.session_runtime
            .retired_storage
            .slots
            .get(id)
            .is_some_and(|slot| !slot.pending.is_empty())
    }

    pub(super) fn has_retired_agent(&self, id: &AgentId) -> bool {
        self.session_runtime
            .retired_storage
            .slots
            .get(id)
            .is_some_and(|slot| slot.phase != Phase::Adopted)
    }

    #[cfg(test)]
    pub(super) fn retired_agent_storage_is_cold(&self, id: &AgentId) -> bool {
        let storage = &self.session_runtime.retired_storage;
        storage
            .slots
            .get(id)
            .is_some_and(|slot| slot.phase == Phase::Cold && slot.pending.is_empty())
            && storage
                .active
                .as_ref()
                .is_none_or(|(active, _)| active != id)
    }

    /// Historical membership proves identity without taking a journal lock.
    pub(super) fn is_unloaded_metadata_target(&self, id: &AgentId) -> bool {
        let registry = &self.agent_runtime.agent_registry;
        registry.roster_durable_ever_loaded.contains(id)
            && registry.roster_ever_loaded.contains(id)
            && !registry.roster_loaded.contains(id)
            && !self
                .session_runtime
                .agent_store
                .has_managed_persistence_lease(id)
    }

    /// A transient writer for a historical member does not establish sender
    /// journal affinity. Keep the session fallback until membership commits.
    pub(super) fn historical_sender_without_membership(&self, id: &AgentId) -> bool {
        self.session_runtime
            .retired_storage
            .slots
            .get(id)
            .is_some_and(|slot| !slot.retired_here)
    }

    /// Retain journal affinity only for publications permitted on an
    /// unavailable target.
    pub(super) fn retired_publication_target(&self, event: &Event) -> Option<AgentId> {
        let id = match event {
            Event::AgentMessageSent(sent)
                if self.historical_sender_without_membership(&sent.sender_id) =>
            {
                return None;
            }
            Event::AgentMessageSent(sent) => &sent.sender_id,
            Event::AgentMetadataSet(set) => &set.agent_id,
            Event::AgentMetadataUnset(unset) => &unset.agent_id,
            Event::AgentDisplayNameSet(set) => &set.agent_id,
            _ => {
                let target = event.message_agent_target()?;
                let parsed = AgentId::parse(target.as_str()).ok()?;
                return self
                    .session_runtime
                    .retired_storage
                    .slots
                    .contains_key(&parsed)
                    .then_some(parsed);
            }
        };
        (self.session_runtime.retired_storage.slots.contains_key(id)
            || (matches!(
                event,
                Event::AgentMetadataSet(_) | Event::AgentMetadataUnset(_)
            ) && self.is_unloaded_metadata_target(id)))
        .then(|| id.clone())
    }

    /// The RPC answers at route retirement, independent of physical lock
    /// release.
    pub(super) fn retire_unloaded_storage(&mut self, id: &AgentId, lease: PersistenceLease) {
        let store = &self.session_runtime.agent_store;
        if !store
            .managed_persistence_lease(id)
            .is_some_and(|current| current.is_same_generation_as(&lease))
        {
            self.emit_harness_failure(&format!(
                "unloaded agent `{id}` lost its selected storage generation"
            ));
            return;
        }
        let Some(creation) = store
            .loaded_agent_creation_record(id)
            .map(|event| event.observation_id)
        else {
            self.emit_harness_failure(&format!(
                "unloaded agent `{id}` has no validated creation record"
            ));
            return;
        };
        let storage = &mut self.session_runtime.retired_storage;
        let pending = storage
            .slots
            .remove(id)
            .map(|slot| slot.pending)
            .unwrap_or_default();
        storage.slots.insert(
            id.clone(),
            Slot {
                lease: Some(lease),
                creation: Some(creation),
                retired_here: true,
                phase: Phase::Original,
                handoff: None,
                pending,
            },
        );
        storage.scheduled.insert(id.clone());
        self.drive_retired_storage();
    }

    /// Share one FIFO with explicit reload. After the first cold recovery,
    /// pin subsequent opens to the creation retained by the store.
    fn ensure_historical_slot(&mut self, id: &AgentId) {
        let store = &self.session_runtime.agent_store;
        self.session_runtime
            .retired_storage
            .slots
            .entry(id.clone())
            .or_insert_with(|| Slot {
                phase: Phase::Cold,
                lease: None,
                creation: store
                    .loaded_agent_creation_record(id)
                    .map(|record| record.observation_id),
                retired_here: false,
                pending: VecDeque::new(),
                handoff: None,
            });
    }

    pub(super) fn defer_retired_publication(&mut self, id: AgentId, publish: RetiredPublication) {
        if matches!(
            publish.event(),
            Event::AgentMetadataSet(_) | Event::AgentMetadataUnset(_)
        ) {
            self.ensure_historical_slot(&id);
        } else if !self.session_runtime.retired_storage.slots[&id].retired_here {
            publish.reject(self, "agent membership has not committed");
            return;
        }
        let bytes = Self::encoded_emit_size(publish.event(), true);
        self.queue_retired_demand(id, bytes, Demand::Publish(Box::new(publish)));
    }

    fn queue_retired_demand(&mut self, id: AgentId, bytes: usize, demand: Demand) {
        let storage = &mut self.session_runtime.retired_storage;
        let reason = if storage.slots[&id].phase == Phase::Failed {
            Some("storage generation is fenced after a failed retirement")
        } else if storage.queued_count >= PENDING_LIMIT
            || bytes > PENDING_BYTES.saturating_sub(storage.queued_bytes)
        {
            Some("historical publication queue is full")
        } else {
            None
        };
        if let Some(reason) = reason {
            self.reject_retired_demand(&id, demand, reason);
            self.discard_cold_attempt(&id);
            return;
        }
        storage
            .slots
            .get_mut(&id)
            .expect("registered target")
            .pending
            .push_back((bytes, demand));
        storage.queued_count += 1;
        storage.queued_bytes += bytes;
        storage.scheduled.insert(id);
        self.drive_retired_storage();
    }

    fn reject_retired_demand(&mut self, id: &AgentId, demand: Demand, reason: &str) {
        let reason = format!("failed to access unloaded agent `{id}`: {reason}");
        match demand {
            Demand::Operator(request) => {
                return request.reply(self, LoadOutcome::StorageUnavailable);
            }
            Demand::Publish(publish) => publish.reject(self, &reason),
            Demand::Load(load) => self.reject_retired_reload(id, load, &reason),
        }
        self.emit_harness_failure(&reason);
    }

    /// Defer scheduling to a fresh loop turn; publication and history handoffs
    /// can re-enter.
    pub(super) fn drive_retired_storage(&mut self) {
        let storage = &mut self.session_runtime.retired_storage;
        if storage.scheduled.is_empty() || storage.active.is_some() || storage.wake_pending {
            return;
        }
        storage.wake_pending = true;
        let _ = self.runtime_io.tx.send(HarnessEvent::Command(
            HarnessCommand::RetiredAgentStorageProgress,
        ));
    }

    pub(super) fn observe_retired_storage(&mut self) {
        let storage = &mut self.session_runtime.retired_storage;
        storage.wake_pending = false;
        if storage.active.is_some() {
            match storage
                .worker
                .as_ref()
                .expect("active worker")
                .results
                .try_recv()
            {
                Ok(outcome) => self.accept_retired_storage_outcome(outcome),
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => {
                    let (id, _) = storage.active.take().expect("active worker");
                    storage.worker = None;
                    storage.lost_handoff = true;
                    self.fail_retired_slot(&id, "storage worker exited");
                }
            }
        }
        self.run_retired_storage(false);
    }

    fn run_retired_storage(&mut self, shutdown: bool) {
        let storage = &self.session_runtime.retired_storage;
        let mut candidates: Vec<_> = storage.scheduled.iter().cloned().collect();
        if let Some(last) = &storage.last_served {
            let resume = candidates.partition_point(|id| id <= last);
            candidates.rotate_left(resume);
        }
        for id in candidates {
            if self.session_runtime.retired_storage.active.is_some() {
                break;
            }
            let phase = self.session_runtime.retired_storage.slots[&id].phase;
            if matches!(phase, Phase::Transient | Phase::Adopted)
                || (shutdown && phase == Phase::Original)
            {
                self.deliver_retired_demands(&id, shutdown);
                if self
                    .session_runtime
                    .retired_storage
                    .slots
                    .get(&id)
                    .is_none_or(|slot| slot.handoff.is_some())
                {
                    continue;
                }
            }
            let storage = &self.session_runtime.retired_storage;
            let slot = &storage.slots[&id];
            let reopen = slot.phase == Phase::Cold;
            if (reopen && slot.pending.is_empty()) || slot.phase == Phase::Failed {
                self.session_runtime.retired_storage.scheduled.remove(&id);
                self.discard_cold_attempt(&id);
                continue;
            }
            if !reopen
                && ((shutdown && slot.pending.is_empty())
                    || (!shutdown && self.history_request_pin(&id).is_some()))
            {
                continue;
            }
            if let Err(error) = self.start_retired_storage_job(&id, reopen) {
                self.fail_retired_slot(&id, &error);
            }
        }
    }

    fn start_retired_storage_job(&mut self, id: &AgentId, reopen: bool) -> Result<(), String> {
        let storage = &mut self.session_runtime.retired_storage;
        if storage.worker.is_none() {
            storage.worker =
                Some(Worker::start(self.runtime_io.tx.clone()).map_err(|e| e.to_string())?);
        }
        let slot = &storage.slots[id];
        let job = if reopen {
            let prepare = self
                .session_runtime
                .agent_store
                .existing_agent_preparation(id)
                .map_err(|e| e.to_string())?;
            Job::Recover(match slot.creation {
                Some(id) => prepare.expect_creation(id),
                None => prepare.historical_member(),
            })
        } else {
            let owner = self
                .session_runtime
                .persistence_owner
                .as_ref()
                .ok_or("missing persistence owner")?;
            Job::Release(
                owner
                    .begin_agent_release(slot.lease.as_ref().expect("open writer"), RELEASE_TIMEOUT)
                    .map_err(|e| e.to_string())?,
            )
        };
        storage.worker.as_ref().expect("started").submit(job)?;
        storage.last_served = Some(id.clone());
        storage.active = Some((id.clone(), slot.lease.clone()));
        Ok(())
    }

    fn accept_retired_storage_outcome(&mut self, outcome: Outcome) {
        let storage = &mut self.session_runtime.retired_storage;
        let (id, prior) = storage.active.take().expect("one result per operation");
        let matches = storage
            .slots
            .get(&id)
            .is_some_and(|slot| match (&slot.lease, &prior) {
                (Some(a), Some(b)) => a.is_same_generation_as(b),
                (None, None) => true,
                _ => false,
            });
        match outcome {
            Outcome::Released(Ok(proof)) if matches => {
                match self
                    .session_runtime
                    .agent_store
                    .finish_released_agent(&proof)
                {
                    Ok(()) => storage.slots.get_mut(&id).expect("matched").phase = Phase::Cold,
                    Err(error) => self.fail_retired_slot(&id, &error.to_string()),
                }
            }
            Outcome::Released(Err(error)) => self.fail_retired_slot(&id, &error.to_string()),
            Outcome::Recovered(Err(error)) => {
                use tau_core::AgentStoreError::Persistence;
                use tau_core::PersistenceAdmissionError as Error;
                let outcome = match &error {
                    Persistence(Error::StreamLocked) => LoadOutcome::JournalLocked,
                    Persistence(Error::StreamNotFound) => LoadOutcome::JournalMissing,
                    Persistence(Error::PermissionDenied(_)) => LoadOutcome::AccessDenied,
                    Persistence(Error::Lifecycle(_)) => LoadOutcome::InvalidJournal,
                    _ => LoadOutcome::StorageUnavailable,
                };
                storage.scheduled.remove(&id);
                while let Some(demand) = self.pop_retired_demand(&id) {
                    match demand {
                        Demand::Operator(request) => request.reply(self, outcome),
                        other => self.reject_retired_demand(&id, other, &error.to_string()),
                    }
                }
                self.discard_cold_attempt(&id);
            }
            Outcome::Recovered(Ok(agent)) => {
                let creation = agent.creation_observation_id();
                let lease = agent.lease().clone();
                if !matches {
                    storage.uninstalled.push(lease);
                    self.emit_harness_failure("discarded stale historical storage recovery");
                    return;
                }
                match self
                    .session_runtime
                    .agent_store
                    .install_recovered_agent(*agent)
                {
                    Ok(()) => {
                        let slot = storage.slots.get_mut(&id).expect("matched");
                        slot.lease = Some(lease);
                        slot.creation = creation;
                        slot.phase = Phase::Transient;
                    }
                    Err(error) => {
                        storage.uninstalled.push(lease);
                        self.fail_retired_slot(&id, &error.to_string());
                    }
                }
            }
            Outcome::Released(Ok(_)) => {
                self.emit_harness_failure("discarded stale historical storage release")
            }
        }
    }

    fn pop_retired_demand(&mut self, id: &AgentId) -> Option<Demand> {
        let storage = &mut self.session_runtime.retired_storage;
        let (bytes, demand) = storage.slots.get_mut(id)?.pending.pop_front()?;
        storage.queued_bytes -= bytes;
        storage.queued_count -= 1;
        Some(demand)
    }

    fn discard_cold_attempt(&mut self, id: &AgentId) {
        let storage = &mut self.session_runtime.retired_storage;
        if storage
            .slots
            .get(id)
            .is_some_and(|s| !s.retired_here && s.pending.is_empty() && s.phase == Phase::Cold)
        {
            storage.slots.remove(id);
            storage.scheduled.remove(id);
        }
    }

    fn fail_retired_slot(&mut self, id: &AgentId, reason: &str) {
        self.session_runtime.retired_storage.scheduled.remove(id);

        self.session_runtime
            .retired_storage
            .slots
            .get_mut(id)
            .expect("registered")
            .phase = Phase::Failed;
        self.emit_harness_failure(&format!(
            "storage retirement for `{id}` is fenced: {reason}"
        ));
        while let Some(demand) = self.pop_retired_demand(id) {
            self.reject_retired_demand(id, demand, reason);
        }
    }

    fn deliver_retired_demands(&mut self, id: &AgentId, shutdown: bool) {
        loop {
            let Some(slot) = self.session_runtime.retired_storage.slots.get(id) else {
                return;
            };
            if slot.phase == Phase::Original && !shutdown {
                return; // Nested unload selected a new retirement.
            }
            match slot.pending.front() {
                None => {
                    if slot.phase == Phase::Adopted {
                        let storage = &mut self.session_runtime.retired_storage;
                        storage.slots.remove(id);
                        storage.scheduled.remove(id);
                    }
                    return;
                }
                Some((_, Demand::Publish(_))) => {
                    let Some(Demand::Publish(publish)) = self.pop_retired_demand(id) else {
                        unreachable!()
                    };
                    publish.commit(self);
                }
                Some((_, Demand::Operator(request))) => {
                    let result = if !shutdown
                        && slot.phase == Phase::Transient
                        && self.operator_load_current(request)
                    {
                        self.prepare_operator_runtime(id)
                    } else {
                        Err(LoadOutcome::TransitionRejected)
                    };
                    match result {
                        Ok(runtime) => {
                            let slot = self
                                .session_runtime
                                .retired_storage
                                .slots
                                .get_mut(id)
                                .expect("selected");
                            let (bytes, Demand::Operator(request)) =
                                slot.pending.pop_front().expect("head")
                            else {
                                unreachable!()
                            };
                            slot.pending.push_front((
                                bytes,
                                Demand::Load(Reload {
                                    cid: id.clone(),
                                    incarnation: runtime.identity.runtime_incarnation,
                                    session: request.session,
                                    metadata: Vec::new(),
                                    start: None,
                                    operator: Some((request, Box::new(runtime))),
                                }),
                            ));
                        }
                        Err(outcome) => {
                            let Some(Demand::Operator(request)) = self.pop_retired_demand(id)
                            else {
                                unreachable!()
                            };
                            request.reply(self, outcome);
                        }
                    }
                }
                Some((_, Demand::Load(load))) => {
                    let current = !shutdown
                        && slot.phase == Phase::Transient
                        && self.reload_is_current(id, load);
                    if let Some((init, ticket)) = &slot.handoff {
                        if current && ticket.strong_count() != 0 {
                            return;
                        }
                        let init = init.clone();
                        self.session_runtime
                            .retired_storage
                            .slots
                            .get_mut(id)
                            .expect("selected")
                            .handoff = None;
                        self.abandon_retired_history_load(id, &init);
                    } else if current {
                        let start = load.start;
                        self.begin_retired_reload(id, start);
                        continue;
                    }
                    let Some(Demand::Load(load)) = self.pop_retired_demand(id) else {
                        unreachable!()
                    };
                    self.reject_retired_demand(
                        id,
                        Demand::Load(load),
                        "explicit load did not commit",
                    );
                }
            }
        }
    }

    /// Resolve waiting publications under one total shutdown budget. Ordinary
    /// group release adopts idle or failed exact retirements still in the
    /// store.
    pub(super) fn settle_retired_storage(&mut self, deadline: Instant) -> Result<(), HarnessError> {
        loop {
            self.run_retired_storage(true);
            let storage = &self.session_runtime.retired_storage;
            if storage.active.is_none() {
                if storage.lost_handoff {
                    return Err(HarnessError::Participant(
                        "unloaded-agent storage worker lost a writer handoff".to_owned(),
                    ));
                }
                return Ok(());
            }
            let result = storage
                .worker
                .as_ref()
                .expect("active worker")
                .results
                .recv_timeout(deadline.saturating_duration_since(Instant::now()));
            match result {
                Ok(outcome) => self.accept_retired_storage_outcome(outcome),
                Err(_) => {
                    return Err(HarnessError::Participant(
                        "unloaded-agent storage did not settle before shutdown".to_owned(),
                    ));
                }
            }
        }
    }

    pub(super) fn uninstalled_retired_leases(&self) -> &[PersistenceLease] {
        &self.session_runtime.retired_storage.uninstalled
    }
}
