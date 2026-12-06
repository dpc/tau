//! Omitted history is a collision veto, never a receipt. Fingerprint exactly
//! the omitted keys so a missing or lagging journal cannot establish coverage.
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, sync_channel};
use std::thread;

use super::*;

#[cfg(test)]
mod tests;

const JOURNALS: usize = 32;
const READ_BYTES: u64 = 64 << 20;
const KEYS: usize = 4096;

/// Immutable owner of a stream contributing omitted keys.
#[derive(Clone, Eq, PartialEq, Hash)]
pub(super) enum Journal {
    Agent(AgentId, Option<ObservationId>),
    Session,
}

/// Constant-size commitment per owner. Holding a hash instead of every old
/// ID keeps ordinary, never-enrolled publishers out of the candidate index.
#[derive(Default, Clone, PartialEq, Eq)]
pub(super) struct Stamp {
    count: usize,
    digest: [u8; 32],
}
impl Stamp {
    fn push(&mut self, record: Option<(u64, ObservationId)>, id: &MessageFactId) {
        let mut h = blake3::Hasher::new();
        h.update(&self.digest);
        if let Some((seq, obs)) = record {
            h.update(&seq.to_le_bytes());
            h.update(obs.as_bytes());
        }
        h.update(id.as_str().as_bytes());
        self.digest = *h.finalize().as_bytes();
        self.count += 1;
    }
}

type Blockers = HashSet<MessageFactId>;
#[derive(Default)]
pub(super) enum HistoricalCut {
    #[default]
    Empty,
    Census(HashMap<Journal, Stamp>),
    Reading(Receiver<Option<Blockers>>),
    Partial,
}
impl HistoricalCut {
    pub(super) fn omit(
        &mut self,
        journal: Journal,
        obs: Option<(u64, ObservationId)>,
        id: &MessageFactId,
    ) {
        if matches!(self, Self::Empty) {
            *self = Self::Census(HashMap::new());
        }
        let Self::Census(map) = self else { return };
        if map.len() == JOURNALS && !map.contains_key(&journal) {
            *self = Self::Partial;
            return;
        }
        let stamp = map.entry(journal).or_default();
        if stamp.count == KEYS {
            *self = Self::Partial;
            return;
        }
        stamp.push(obs, id);
    }
}

impl Evidence {
    /// Verify the overlapping omitted prefix before counting a complete import
    /// afresh. A fork may preserve the creation and every sequence number.
    pub(super) fn observe_import(
        &mut self,
        session: &tau_proto::SessionId,
        agent: &AgentId,
        creation: Option<ObservationId>,
        records: &[tau_core::PersistedAgentEvent],
    ) {
        let journal = Journal::Agent(agent.clone(), creation);
        let mut overlaps: HashMap<_, _> = self
            .omitted_legacy
            .iter()
            .filter_map(|(publisher, cut)| {
                let HistoricalCut::Census(map) = cut else {
                    return None;
                };
                Some((
                    publisher.clone(),
                    (map.get(&journal)?.clone(), Stamp::default()),
                ))
            })
            .collect();
        for r in records {
            self.enroll(session, &r.event);
            if let Event::MessageDelivered(m) = &r.event
                && let Some((expected, actual)) = overlaps.get_mut(&m.publisher_extension_id)
                && actual.count < expected.count
                && !foreign_delivery(m, session, agent, creation)
            {
                actual.push(Some((r.seq.get(), r.observation_id)), &m.message_id);
            }
        }
        for (publisher, (expected, actual)) in overlaps {
            let cut = self
                .omitted_legacy
                .get_mut(&publisher)
                .expect("captured census");
            if actual != expected {
                *cut = HistoricalCut::Partial;
            } else if !self.publishers.contains_key(&publisher)
                && let HistoricalCut::Census(map) = cut
            {
                // The caller now folds the entire validated import, including
                // any new suffix. If this import enrolled the publisher, keep
                // its old census: even a matching record may now claim a
                // binding. Only the worker may resolve that census as vetoes.
                map.remove(&journal);
            }
        }
        for r in records {
            self.observe(
                session,
                agent,
                creation,
                (r.seq.get(), r.observation_id),
                &r.event,
            );
        }
    }
}

/// Includes work still running after its session generation was dropped.
struct Permit;
static ACTIVE: AtomicUsize = AtomicUsize::new(0);
impl Permit {
    fn take() -> Option<Self> {
        ACTIVE
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < 2).then_some(n + 1)
            })
            .ok()
            .map(|_| Self)
    }
}
impl Drop for Permit {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(1, Ordering::Relaxed);
    }
}

enum Input {
    Managed(tau_core::AgentHistoryPrefix),
    Inactive(std::sync::Arc<tau_core::SemanticPersistenceOwner>),
    Session,
}
struct Read {
    agents: PathBuf,
    session_dir: PathBuf,
    session: tau_proto::SessionId,
    publisher: MessagePublisherId,
    inputs: Vec<(Journal, Stamp, Input)>,
}
impl Harness {
    #[cfg(test)]
    pub(in crate::harness) fn native_backfill_outstanding(
        &self,
        publisher: &MessagePublisherId,
    ) -> bool {
        matches!(
            self.extensions
                .channel_routes
                .evidence
                .omitted_legacy
                .get(publisher),
            Some(HistoricalCut::Census(_) | HistoricalCut::Reading(_))
        )
    }

    pub(super) fn backfill_ready(&mut self, publisher: &MessagePublisherId) -> bool {
        let Some(cut) = self.native_evidence().omitted_legacy.get_mut(publisher) else {
            return true;
        };
        match cut {
            HistoricalCut::Reading(rx) => match rx.try_recv() {
                Ok(Some(ids)) => {
                    let store = self.native_evidence();
                    let domain = store.publishers.get_mut(publisher).expect("enrolled");
                    for id in ids {
                        domain.observe(id, Candidate::Unverifiable);
                    }
                    store.omitted_legacy.remove(publisher);
                    return true;
                }
                Ok(None) | Err(TryRecvError::Disconnected) => *cut = HistoricalCut::Partial,
                Err(TryRecvError::Empty) => (),
            },
            HistoricalCut::Census(_) => self.start_backfill(publisher),
            HistoricalCut::Empty | HistoricalCut::Partial => (),
        }
        false
    }

    fn start_backfill(&mut self, publisher: &MessagePublisherId) {
        let Some(permit) = Permit::take() else {
            return;
        };
        let store = self.native_evidence();
        // Enroll before releasing the cut. All subsequent commits, including
        // imported histories, update the ordinary domain during this read.
        store.publishers.entry(publisher.clone()).or_default();
        let cut = store.omitted_legacy.get_mut(publisher).expect("census");
        let HistoricalCut::Census(map) = std::mem::replace(cut, HistoricalCut::Partial) else {
            unreachable!()
        };
        let agents = &self.session_runtime.agent_store;
        let mut read = Read {
            agents: agents.agents_dir().to_owned(),
            session_dir: self
                .sessions_dir()
                .join(self.session_runtime.current_session_id.as_str()),
            session: self.session_runtime.current_session_id.clone(),
            publisher: publisher.clone(),
            inputs: Vec::new(),
        };
        for (journal, stamp) in map {
            let input = match &journal {
                Journal::Agent(id, Some(_)) if agents.has_managed_persistence_lease(id) => {
                    let Ok(Some(prefix)) = agents.agent_history_prefix(id) else {
                        return;
                    };
                    Input::Managed(prefix)
                }
                Journal::Agent(_, Some(_)) if !agents.is_memory_only() => {
                    let Some(owner) = self.session_runtime.persistence_owner.clone() else {
                        return;
                    };
                    Input::Inactive(owner)
                }
                Journal::Session if self.session_runtime.storage_mode.is_durable() => {
                    Input::Session
                }
                _ => return,
            };
            read.inputs.push((journal, stamp, input));
        }
        let (tx, rx) = sync_channel(1);
        if thread::Builder::new()
            .name("tau-native-backfill".into())
            .spawn(move || {
                let _permit = permit;
                let _ = tx.send(read.run());
            })
            .is_ok()
        {
            *self
                .native_evidence()
                .omitted_legacy
                .get_mut(publisher)
                .expect("enrolled") = HistoricalCut::Reading(rx);
        }
    }
}

/// The worker can add vetoes only; it never reconstructs a live pin or a
/// receipt.
struct Verify<'a> {
    journal: &'a Journal,
    publisher: &'a MessagePublisherId,
    session: &'a tau_proto::SessionId,
    expected: Stamp,
    actual: Stamp,
    ids: &'a mut Blockers,
}
impl Verify<'_> {
    fn observe(&mut self, event: &Event, record: Option<(u64, ObservationId)>) {
        let Event::MessageDelivered(m) = event else {
            return;
        };
        if self.actual.count == self.expected.count || &m.publisher_extension_id != self.publisher {
            return;
        }
        if let Journal::Agent(agent, creation) = self.journal
            && foreign_delivery(m, self.session, agent, *creation)
        {
            return;
        }
        self.actual.push(record, &m.message_id);
        if self.ids.len() <= KEYS && m.message_id.as_str().len() <= 256 {
            self.ids.insert(m.message_id.clone());
        }
    }
    fn agent_record(&mut self, r: &tau_core::PersistedAgentEvent) -> Option<()> {
        let Journal::Agent(agent, Some(creation)) = self.journal else {
            return None;
        };
        if r.seq.get() == 0
            && (r.observation_id != *creation
                || !matches!(&r.event, Event::AgentStarted(s) if &s.agent_id == agent))
        {
            return None;
        }
        self.observe(&r.event, Some((r.seq.get(), r.observation_id)));
        Some(())
    }
    fn read(
        &mut self,
        input: Input,
        agents: &std::path::Path,
        session_dir: &std::path::Path,
        budget: u64,
    ) -> Option<u64> {
        match input {
            Input::Managed(prefix) => {
                let bytes = prefix.encoded_bytes();
                if budget < bytes {
                    return None;
                }
                for r in prefix.read().ok()? {
                    self.agent_record(&r)?;
                }
                Some(bytes)
            }
            Input::Inactive(owner) => {
                let Journal::Agent(agent, _) = self.journal else {
                    return None;
                };
                let snapshot =
                    tau_core::AgentJournalSnapshot::capture_bounded(agents, agent.clone(), budget)
                        .ok()?;
                let mut records = snapshot.records(agent).ok()?;
                for r in records.by_ref() {
                    let record = r.ok()?;
                    owner
                        .authorize_agent_records(agent, std::slice::from_ref(&record))
                        .ok()?;
                    self.agent_record(&record)?;
                }
                Some(records.consumed_bytes())
            }
            Input::Session => {
                tau_core::visit_bounded_session_history(session_dir, self.session, budget, |r| {
                    self.observe(&r.event, None)
                })
                .ok()
            }
        }
    }
}
impl Read {
    fn run(self) -> Option<Blockers> {
        let mut bytes = READ_BYTES;
        let mut ids = Blockers::new();
        for (journal, expected, input) in self.inputs {
            let mut check = Verify {
                journal: &journal,
                publisher: &self.publisher,
                session: &self.session,
                expected,
                actual: Stamp::default(),
                ids: &mut ids,
            };
            bytes =
                bytes.checked_sub(check.read(input, &self.agents, &self.session_dir, bytes)?)?;
            if check.actual != check.expected || ids.len() > KEYS {
                return None;
            }
        }
        Some(ids)
    }
}
