//! Fixed-size dispatch binding registry. Idle sockets do not pin registry
//! locks.

use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use super::{DispatchCorrelation, PromptPayload, valid_id};
use crate::common::StreamState;

/// A worker's fixed dispatch table and total candidate count. Production has
/// one instance; test workers need independent capacity and identities.
pub(super) struct Registry {
    /// Number of candidate reservations including in-flight and pending work.
    pub(super) candidates: AtomicUsize,
    /// Last issued key. Zero is reserved for disabled readers.
    last_key: AtomicU64,
    /// Only the real owner can keep a binding live between observations.
    windows: [Mutex<Weak<Window>>; 256],
}

impl Default for Registry {
    fn default() -> Self {
        Self {
            candidates: AtomicUsize::new(0),
            last_key: AtomicU64::new(0),
            windows: std::array::from_fn(|_| Mutex::default()),
        }
    }
}

/// Immutable capture destination and one accepted terminal's validated ID.
pub(in crate::responses::ws) struct Window {
    /// Unique process-local dispatch key; not a socket or prompt identity.
    pub(super) key: u64,
    /// Shared capture FIFO submissions for this dispatch.
    submitted: AtomicU8,
    /// Session authorized by this dispatch.
    pub(super) session: tau_proto::SessionId,
    /// Actual prompt, not an upstream logical-turn identity.
    pub(super) prompt: tau_proto::AgentPromptId,
    /// One-based finite attempt.
    pub(super) logical_attempt: u64,
    /// One-based transport dispatch within the attempt.
    pub(super) wire_dispatch: u64,
    /// Filled only by the successful synchronous semantic owner.
    pub(super) terminal_id: OnceLock<Box<str>>,
}

impl Registry {
    fn slot(&self, key: u64) -> &Mutex<Weak<Window>> {
        &self.windows[(key % self.windows.len() as u64) as usize]
    }

    /// Try one fixed registry slot; a busy slot omits the dispatch. The owner
    /// holds the strong reference, so revocation never waits for this table.
    pub(super) fn register(
        &self,
        request: &PromptPayload<'_>,
        prompt: &str,
        correlation: &DispatchCorrelation,
    ) -> Option<Arc<Window>> {
        if prompt.len() > tau_proto::SESSION_SCOPED_ID_MAX_LEN {
            return None;
        }
        let last = self.last_key.load(Ordering::Relaxed);
        let key = last.checked_add(1)?;
        self.last_key
            .compare_exchange(last, key, Ordering::Relaxed, Ordering::Relaxed)
            .ok()?;
        let mut slot = self.slot(key).try_lock().ok()?;
        if slot.strong_count() != 0 {
            return None;
        }
        let window = Arc::new(Window {
            key,
            submitted: AtomicU8::new(0),
            session: request.session_id.clone(),
            prompt: tau_proto::AgentPromptId::parse(prompt).ok()?,
            logical_attempt: correlation.logical_attempt(),
            wire_dispatch: correlation.wire_dispatch_index(),
            terminal_id: OnceLock::new(),
        });
        *slot = Arc::downgrade(&window);
        Some(window)
    }

    /// Require both the live original owner and its exact dispatch key; a
    /// recycled table index must never route an earlier report.
    pub(super) fn lookup(&self, key: u64) -> Option<Arc<Window>> {
        self.slot(key)
            .try_lock()
            .ok()?
            .upgrade()
            .filter(|window| window.key == key)
    }
}

impl Window {
    /// Limit competition with other private captures, including repeated
    /// reports. Only the diagnostic worker writes this counter.
    pub(super) fn admit_report(&self) -> bool {
        let n = self.submitted.load(Ordering::Relaxed);
        if 4 <= n {
            return false;
        }
        self.submitted.store(n + 1, Ordering::Relaxed);
        true
    }

    /// Bind only the ID on the accepted terminal itself, never an earlier or
    /// cached fallback ID. Disagreement with the parser's result is omission.
    pub(in crate::responses::ws) fn bind(&self, state: &StreamState) {
        let id = state
            .provider_terminal_event
            .as_ref()
            .and_then(|v| v.pointer("/response/id"))
            .and_then(|v| v.as_str());
        if let Some(id) = id.filter(|id| valid_id(id) && Some(*id) == state.response_id.as_deref())
        {
            let _ = self.terminal_id.set(id.into());
        }
    }
}
