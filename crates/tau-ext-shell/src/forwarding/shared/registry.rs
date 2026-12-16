//! Serialize retirement with installation of newly created controls.
use std::collections::HashMap;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};

use tau_proto::AgentId;

use super::Caller;
use super::setup::Control;

pub(super) type Controls = Mutex<Option<HashMap<String, Control>>>;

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
        if let Some(owner) = self.owners.lock().expect("socket owners").remove(id) {
            owner.lock().expect("socket controls").take();
        }
    }

    /// Tear down all controls before joining scheduler workers.
    pub(crate) fn clear(&mut self) {
        for (_, owner) in self.owners.lock().expect("socket owners").drain() {
            owner.lock().expect("socket controls").take();
        }
    }
}
