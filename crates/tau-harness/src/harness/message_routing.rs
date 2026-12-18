//! Live derivation of ordinary bridge facts, between report commit and
//! canonical enqueue. No interceptor or writer is held by a cold read.

use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread;

use super::*;

const MAX_PENDING: usize = 64;
const MAX_BYTES: usize = tau_proto::MAX_PROTOCOL_MESSAGE_BYTES as usize;

#[derive(Default)]
pub(super) struct MessageRouting {
    /// The front owns the sole physical read permit until result consumption.
    pending: VecDeque<Pending>,
    /// Publication can synchronously re-enter report derivation.
    active: bool,
    /// Encoded canonical envelopes, including the active head.
    bytes: usize,
    /// Lazy, single blocking reader. No report payload leaves the harness.
    worker: Option<Worker>,
    /// Already-enqueued must-pass facts retain their exact generation during
    /// shutdown's forced interception drain, after new admission is revoked.
    pub(super) closing_generation: Option<SessionGeneration>,
}

struct Pending {
    /// Parsed target used for FIFO ordering even if it becomes local.
    id: AgentId,
    /// Stamped fact, including the original option snapshot.
    event: Event,
    /// Receipt and original session generation.
    admission: ExtensionFrameAdmission,
    /// Charge through completion or rejection.
    bytes: usize,
    /// Preserve an already warm selection while waiting for an older report.
    selected: Option<Selection>,
}

#[derive(Clone, Copy)]
enum Selection {
    Session,
    Agent(Option<tau_proto::ObservationId>),
}

/// Private authority for exactly one immutable canonical publication.
#[derive(Clone)]
pub(super) struct ReportRoute {
    /// Fence a deferred publication against session replacement.
    pub(super) admission: ExtensionFrameAdmission,
    /// A positive result never degrades into session fallback.
    selected: Selection,
}

impl Harness {
    fn local_selection(&self, id: &AgentId) -> Option<Selection> {
        let store = &self.session_runtime.agent_store;
        if let Some(record) = store.loaded_agent_creation_record(id) {
            return Some(Selection::Agent(Some(record.observation_id)));
        }
        let registry = &self.agent_runtime.agent_registry;
        if registry.roster_loaded.contains(id)
            || registry
                .agent_routes
                .get(id.as_str())
                .and_then(|cid| registry.agents.get(cid))
                .is_some_and(|agent| agent.identity.agent_id.as_deref() == Some(id.as_str()))
        {
            return Some(Selection::Agent(None));
        }
        store.local_agent_identity(id).map(|known| {
            if known {
                Selection::Agent(None)
            } else {
                Selection::Session
            }
        })
    }

    /// Only ordinary reports may derive session fallback. Directed and ACK
    /// publications must still have their live journal at commit.
    pub(super) fn message_journal(
        &self,
        event: &Event,
        route: Option<&ReportRoute>,
    ) -> Result<Option<AgentId>, HarnessError> {
        if let Some(route) = route
            && !self.extension_frame_admission_is_current(&route.admission)
            && !(self.session_runtime.message_routing.closing_generation
                == Some(route.admission.session_generation)
                && self.session_runtime.current_session_id == route.admission.session_id)
        {
            return Err(HarnessError::Participant(
                "stale message report generation".into(),
            ));
        }
        let id = event
            .message_agent_target()
            .and_then(|target| AgentId::parse(target.as_str()).ok());
        let local = id.as_ref().and_then(|id| self.local_selection(id));
        let selected = route.map(|route| route.selected);
        match (selected, local) {
            (Some(Selection::Agent(expected)), Some(Selection::Agent(Some(actual))))
                if expected != Some(actual) =>
            {
                Err(HarnessError::Participant(
                    "message target creation changed".into(),
                ))
            }
            (_, Some(Selection::Agent(Some(_)))) => Ok(id),
            (Some(Selection::Session), None | Some(Selection::Session)) => Ok(None),
            _ => Err(tau_core::AgentStoreError::Persistence(
                tau_core::PersistenceAdmissionError::NotPrepared,
            )
            .into()),
        }
    }

    /// Select the journal after authenticating and stamping the raw report.
    pub(super) fn route_message_report(
        &mut self,
        event: Event,
        admission: ExtensionFrameAdmission,
    ) {
        if !self.extension_frame_admission_is_current(&admission) {
            self.emit_harness_failure("message report storage rejected stale session");
            return;
        }
        let Some(id) = event
            .message_agent_target()
            .and_then(|target| AgentId::parse(target.as_str()).ok())
        else {
            self.publish_report(event, admission, Selection::Session);
            return;
        };
        let selected = self.local_selection(&id);
        let routing = &mut self.session_runtime.message_routing;
        if let Some(selection) = selected
            && !routing.pending.iter().any(|entry| entry.id == id)
        {
            self.publish_report(event, admission, selection);
            return;
        }
        let bytes = Self::encoded_emit_size(&event, true);
        if routing.pending.len() >= MAX_PENDING || bytes > MAX_BYTES - routing.bytes {
            self.emit_harness_failure("message report storage routing queue is full");
            return;
        }
        routing.bytes += bytes;
        routing.pending.push_back(Pending {
            id,
            event,
            admission,
            bytes,
            selected,
        });
        if routing.pending.len() == 1 {
            self.start_message_probe();
        }
    }

    fn publish_report(
        &mut self,
        event: Event,
        admission: ExtensionFrameAdmission,
        selected: Selection,
    ) {
        self.enqueue_message_report(
            event,
            ReportRoute {
                admission,
                selected,
            },
        );
    }

    fn start_message_probe(&mut self) {
        while !self.session_runtime.message_routing.active
            && let Some(head) = self.session_runtime.message_routing.pending.front()
        {
            let selection = head.selected.or_else(|| self.local_selection(&head.id));
            let outcome = if !self.extension_frame_admission_is_current(&head.admission) {
                Err("stale session")
            } else if let Some(selected) = selection {
                Ok(selected)
            } else {
                let request = self
                    .session_runtime
                    .agent_store
                    .agent_identity_probe(&head.id);
                let routing = &mut self.session_runtime.message_routing;
                if routing.worker.is_none() {
                    routing.worker = Worker::start(self.runtime_io.tx.clone()).ok();
                }
                if let Some(worker) = &routing.worker
                    && worker.jobs.try_send(request).is_ok()
                {
                    routing.active = true;
                    return;
                }
                routing.worker = None;
                Err("identity worker unavailable")
            };
            self.finish_message_probe(outcome);
        }
    }

    fn finish_message_probe(&mut self, outcome: Outcome) {
        let routing = &mut self.session_runtime.message_routing;
        routing.active = false;
        let head = routing.pending.pop_front().expect("charged message probe");
        routing.bytes -= head.bytes;
        if !self.extension_frame_admission_is_current(&head.admission) {
            self.emit_harness_failure("message report storage rejected stale session");
        } else {
            match outcome {
                Ok(selected) => {
                    let selected = match selected {
                        Selection::Session => self.local_selection(&head.id).unwrap_or(selected),
                        _ => selected,
                    };
                    self.publish_report(head.event, head.admission, selected);
                }
                Err(reason) => self.emit_harness_failure(&format!(
                    "message report storage failed for `{}`: {reason}",
                    head.id
                )),
            }
        }
    }

    /// Consume one result without parking live publication.
    pub(super) fn observe_message_probe(&mut self) {
        let routing = &mut self.session_runtime.message_routing;
        if routing.pending.is_empty() {
            return;
        }
        let outcome = match routing
            .worker
            .as_ref()
            .expect("active reader")
            .results
            .try_recv()
        {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                routing.worker = None;
                Err("identity worker stopped")
            }
        };
        self.finish_message_probe(outcome);
        self.start_message_probe();
    }

    /// Bound the entire shutdown drain, including queued cold reads.
    pub(super) fn settle_message_probes(&mut self, deadline: Instant) {
        while !self.session_runtime.message_routing.pending.is_empty() {
            let routing = &mut self.session_runtime.message_routing;
            let outcome = match routing
                .worker
                .as_ref()
                .expect("active reader")
                .results
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Ok(result) => result,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    routing.worker = None;
                    Err("identity worker stopped")
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    *routing = MessageRouting::default();
                    self.emit_harness_failure(
                        "message report storage timed out; rejecting pending reports",
                    );
                    return;
                }
            };
            self.finish_message_probe(outcome);
            self.start_message_probe();
        }
    }
}

type Outcome = Result<Selection, &'static str>;

struct Worker {
    /// One request, never a second before result handoff.
    jobs: SyncSender<tau_core::AgentIdentityProbe>,
    /// Separate from the wake so shutdown can drain just this worker.
    results: Receiver<Outcome>,
}

struct Wake(mpsc::Sender<HarnessEvent>);
impl Wake {
    fn notify(&self) {
        let _ = self
            .0
            .send(HarnessEvent::Command(HarnessCommand::MessageProbeProgress));
    }
}

impl Drop for Wake {
    fn drop(&mut self) {
        self.notify();
    }
}

impl Worker {
    fn start(tx: mpsc::Sender<HarnessEvent>) -> std::io::Result<Self> {
        let (jobs, requests) = mpsc::sync_channel::<tau_core::AgentIdentityProbe>(1);
        let (responses, results) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("tau-message-target".into())
            .spawn(move || {
                // Disconnect before the final wake even during unwinding.
                let wake = Wake(tx);
                let responses = responses;
                while let Ok(request) = requests.recv() {
                    let outcome = request
                        .resolve()
                        .map(|creation| {
                            creation.map_or(Selection::Session, |id| Selection::Agent(Some(id)))
                        })
                        .map_err(|_| "identity probe exceeded journal budget");
                    if responses.send(outcome).is_err() {
                        break;
                    }
                    wake.notify();
                }
            })?;
        Ok(Self { jobs, results })
    }
}
