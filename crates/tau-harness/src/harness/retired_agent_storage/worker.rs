//! Blocking half of exact agent storage handoffs. No operation calls into the
//! harness.

use std::sync::mpsc::{self, Receiver, SyncSender};
use std::{io, thread};

use tau_core::{
    AgentPreparation, AgentStoreError, PendingAgentRelease, PersistenceAdmissionError,
    RecoveredAgent, ReleasedAgent,
};

use crate::event::{HarnessCommand, HarnessEvent};

/// One job at a time, including its unconsumed result.
pub(super) struct Worker {
    /// The scheduler owns the sole admission permit.
    jobs: SyncSender<Job>,
    /// Shutdown can consume the same result without pumping unrelated events.
    pub(super) results: Receiver<Outcome>,
}

pub(super) enum Job {
    Release(PendingAgentRelease),
    Recover(AgentPreparation),
}

pub(super) enum Outcome {
    Released(Result<ReleasedAgent, PersistenceAdmissionError>),
    Recovered(Result<Box<RecoveredAgent>, AgentStoreError>),
}

/// Disconnect the result channel before waking the loop on an unexpected exit.
struct Progress(mpsc::Sender<HarnessEvent>);

impl Progress {
    fn notify(&self) -> bool {
        self.0
            .send(HarnessEvent::Command(
                HarnessCommand::RetiredAgentStorageProgress,
            ))
            .is_ok()
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        self.notify();
    }
}

impl Worker {
    pub(super) fn start(wake: mpsc::Sender<HarnessEvent>) -> io::Result<Self> {
        let (jobs, rx) = mpsc::sync_channel(1);
        let (results, completions) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("tau-unloaded-agent-storage".into())
            .spawn(move || {
                let progress = Progress(wake);
                let completions = results;
                while let Ok(job) = rx.recv() {
                    let result = match job {
                        Job::Release(release) => Outcome::Released(release.wait()),
                        Job::Recover(request) => {
                            Outcome::Recovered(request.recover().map(Box::new))
                        }
                    };
                    if completions.send(result).is_err() || !progress.notify() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            jobs,
            results: completions,
        })
    }

    pub(super) fn submit(&self, job: Job) -> Result<(), &'static str> {
        self.jobs
            .try_send(job)
            .map_err(|_| "unloaded-agent storage worker unavailable")
    }
}
