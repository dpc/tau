//! Serialize retirement with installation of newly created controls.
use std::collections::HashMap;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};

use tau_proto::AgentId;

use super::setup::Control;
use super::{Caller, Slot};

pub(super) type Controls = Mutex<Option<HashMap<String, LiveControl>>>;

/// Field order ensures revocation and path cleanup precede capacity reuse.
/// Drop individual entries under the owner lock so unload cannot observe
/// an empty map before capacity returns. Never join a monitor here.
pub(super) struct LiveControl {
    /// Dropping the control interrupts the detached monitor.
    pub(super) _control: Control,
    /// Reservation transferred from pending setup at commit.
    pub(super) _slot: Slot,
}

fn withdraw(owner: &Controls) {
    let controls = owner.lock().expect("socket controls").take();
    drop(controls);
}

/// Strong ownership belongs only to the runtime. Late jobs can't attach to
/// a successor with the same agent id.
#[derive(Clone, Default)]
pub(crate) struct Registry {
    /// Empty until the agent replay boundary.
    owners: Arc<Mutex<HashMap<AgentId, Arc<Controls>>>>,
    /// Combined live and pending controls across all agents.
    slots: Arc<AtomicUsize>,
    /// Separate cap on pending opens, pending dials and active relays.
    streams: Arc<AtomicUsize>,
}

impl Registry {
    /// Establish a fresh scope on successful initialization.
    pub(crate) fn loaded(&mut self, id: AgentId) {
        self.retire(&id);
        self.owners
            .lock()
            .expect("socket owners")
            .insert(id, Arc::new(Mutex::new(Some(HashMap::new()))));
    }

    /// Capture the agent generation before enqueue.
    pub(crate) fn caller(&self, id: &AgentId) -> Caller {
        Caller {
            owner: self
                .owners
                .lock()
                .expect("socket owners")
                .get(id)
                .map(Arc::downgrade)
                .unwrap_or_default(),
            slots: self.slots.clone(),
            streams: self.streams.clone(),
        }
    }

    /// Withdraw the whole scope including pending commits.
    pub(crate) fn retire(&mut self, id: &AgentId) {
        let owner = self.owners.lock().expect("socket owners").remove(id);
        if let Some(owner) = owner {
            withdraw(&owner);
        }
    }

    /// Tear down all controls before joining scheduler workers.
    pub(crate) fn clear(&mut self) {
        let owners = std::mem::take(&mut *self.owners.lock().expect("socket owners"));
        for owner in owners.into_values() {
            withdraw(&owner);
        }
    }
}
