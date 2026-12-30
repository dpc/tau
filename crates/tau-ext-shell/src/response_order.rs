//! Response-local execution barriers. Only the manual loop mutates queues.

#[cfg(test)]
mod tests;

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use tau_proto::{AgentId, ObservationId, ToolCallId, ToolName, ToolStarted};

use crate::cwd_state::{CwdState, WorkdirSnapshot};
use crate::dir_lock::{DIR_LOCK_TOOL_NAME, DirLockManager};
use crate::display::ToolFailure;
use crate::scheduler::SchedulerConfig;
use crate::tool_started_identity::ToolStartedIdentity;
use crate::{Output, approximate_tool_bytes, send_identity_failure};

/// Exact manual grants established and not yet released by this response.
pub(crate) type Grants = HashMap<PathBuf, ObservationId>;

/// A successful barrier adds a grant, or retires one on unlock.
pub(crate) enum Change {
    Acquired(PathBuf, ObservationId),
    Released(PathBuf),
}

/// Shared with the loop until the last scoped worker or asynchronous owner
/// exits.
#[derive(Default)]
struct Settlement {
    /// Release after automatic guards, cancellation and asynchronous handoffs.
    done: AtomicBool,
    /// Admission was withdrawn before registration by unload or disable.
    revoked: AtomicBool,
    /// Empty for an unsuccessful barrier or ordinary work.
    change: OnceLock<Change>,
}

/// Lifetime token carried by scoped output, including the lifecycle registry.
pub(crate) struct Dispatch {
    /// Grant identities frozen when this phase became runnable.
    pub(crate) grants: Arc<Grants>,
    /// Outcome consumed only after the last scoped output drops.
    settlement: Arc<Settlement>,
    /// Wake the manual loop even with no new protocol traffic.
    waker: Option<tau_client::ManualRuntimeWaker>,
}

impl Dispatch {
    /// Test for withdrawal while holding the backend admission gate.
    pub(crate) fn revoked(&self) -> bool {
        self.settlement.revoked.load(Ordering::Acquire)
    }

    /// Mark a barrier successful after its checked terminal publication.
    pub(crate) fn succeeded(&self, change: Change) {
        let _ = self.settlement.change.set(change);
    }
}

impl Drop for Dispatch {
    fn drop(&mut self) {
        self.settlement.done.store(true, Ordering::Release);
        if let Some(waker) = &self.waker {
            waker.wake();
        }
    }
}

impl Output {
    /// Recheck exact grants before effects, including after automatic lock
    /// waits.
    pub(crate) fn check_grants(
        &self,
        manager: &DirLockManager,
        agent: &AgentId,
    ) -> Result<(), String> {
        if let Some(dispatch) = &self.dispatch
            && !dispatch.grants.is_empty()
        {
            manager.check_grants(agent, &dispatch.grants)?;
        }
        Ok(())
    }
}

/// One direct start, retaining its admission cwd across any intervening
/// barriers.
pub(crate) struct Start {
    /// Wire identity and owned arguments.
    pub(crate) invoke: ToolStarted,
    /// Canonical extension-local name.
    pub(crate) local: ToolName,
    /// Snapshot before any earlier setter can commit while parked.
    pub(crate) cwd: Result<WorkdirSnapshot, String>,
}

impl Start {
    /// Settle a parked start without scheduler admission.
    pub(crate) fn report_cancelled(self, tx: &Output) {
        let label = crate::tools::request_label(self.local.as_str(), &self.invoke.arguments);
        let _ =
            tx.report_tool_terminal(tau_proto::Event::ToolCancelled(tau_proto::ToolCancelled {
                call_id: self.invoke.call_id,
                tool_name: self.invoke.tool_name,
                tool_type: tau_proto::ToolType::Function,
                output: None,
                captured_output: None,
                presentation: Default::default(),
                display: Some(crate::display::cancelled(&label)),
            }));
    }

    fn barrier(&self) -> bool {
        self.local == DIR_LOCK_TOOL_NAME
    }

    fn reject(self, tx: &Output, reason: &str) {
        let (identity, _) = ToolStartedIdentity::split(self.invoke, self.local);
        let _ = send_identity_failure(identity, ToolFailure::new(reason), tx);
    }
}

/// One provider declaration at one agent. Older declarations only drain.
struct Scope {
    /// Session-local lock owner.
    agent: AgentId,
    /// Opaque provider response identity.
    declaration: ObservationId,
    /// Retain the latest cursor even between non-overlapping live starts.
    current: bool,
    /// Count received barriers independently of execution progress.
    received: u32,
    /// Reject new arrivals without disrupting earlier queued cleanup.
    closed: bool,
    /// Direct starts not yet handed to the worker scheduler.
    pending: VecDeque<Start>,
    /// Every dispatched call remains here through actual settlement.
    running: Vec<(ToolCallId, Arc<Settlement>)>,
    /// A running barrier always has exclusive access to this scope.
    barrier: bool,
    /// Live manual grants inherited by the next phase.
    grants: Arc<Grants>,
}

const SKIPPED: &str = "Skipped after an unsuccessful or missing dir_lock in this response. Check held locks before retrying.";

impl Scope {
    fn revoke_barrier(&self) {
        if self.barrier {
            for (_, settlement) in &self.running {
                settlement.revoked.store(true, Ordering::Release);
            }
        }
    }

    fn ready(&self, barrier: bool) -> bool {
        !self.barrier && (!barrier || self.running.is_empty())
    }

    fn dispatch(&mut self, start: Start, tx: &Output) -> (Start, Output) {
        let settlement = Arc::new(Settlement::default());
        self.running
            .push((start.invoke.call_id.clone(), settlement.clone()));
        self.barrier = start.barrier();
        let mut tx = tx.clone();
        tx.dispatch = Some(Arc::new(Dispatch {
            settlement,
            grants: self.grants.clone(),
            waker: tx
                .failure
                .lock()
                .expect("mandatory output failure lock poisoned")
                .waker
                .clone(),
        }));
        (start, tx)
    }

    fn close_from(&mut self, index: usize, tx: &Output) {
        self.closed = true;
        for start in self.pending.drain(index..) {
            start.reject(tx, SKIPPED);
        }
    }

    fn settle(&mut self, cwd: &CwdState, tx: &Output) {
        let mut failed = false;
        self.running.retain(|(id, result)| {
            if !result.done.load(Ordering::Acquire)
                || cwd.pending_workdir_target(&self.agent, id).is_some()
            {
                return true;
            }
            if self.barrier {
                self.barrier = false;
                match result.change.get() {
                    Some(Change::Acquired(path, grant)) => {
                        Arc::make_mut(&mut self.grants).insert(path.clone(), *grant);
                    }
                    Some(Change::Released(path)) => {
                        Arc::make_mut(&mut self.grants).remove(path);
                    }
                    None => failed = true,
                }
            }
            false
        });
        if failed {
            self.close_from(0, tx);
        }
    }
}

/// Bounded holdback separate from runnable scheduler lanes.
#[derive(Default)]
pub(crate) struct Orders(Vec<Scope>);

impl Orders {
    /// Record starts synchronously in delivery order without waiting for a
    /// batch.
    pub(crate) fn admit(&mut self, start: Start, tx: &Output) -> Option<(Start, Output)> {
        let Some(phase) = start.invoke.invocation_policy.response_phase.as_deref() else {
            return Some((start, tx.clone()));
        };
        let agent = &start.invoke.agent_id;
        let index = self
            .0
            .iter()
            .position(|s| s.agent == *agent && s.declaration == phase.declaration)
            .unwrap_or_else(|| {
                for scope in &mut self.0 {
                    if scope.agent == *agent {
                        scope.current = false;
                    }
                }
                self.0.push(Scope {
                    agent: agent.clone(),
                    declaration: phase.declaration,
                    current: true,
                    received: 0,
                    closed: false,
                    pending: VecDeque::new(),
                    running: Vec::new(),
                    barrier: false,
                    grants: Arc::default(),
                });
                self.0.len() - 1
            });
        let scope = &mut self.0[index];
        if !scope.current || scope.closed || phase.preceding_barriers != scope.received {
            scope.closed = true;
            start.reject(tx, SKIPPED);
            return None;
        }
        scope.received += u32::from(start.barrier());
        if scope.pending.is_empty() && scope.ready(start.barrier()) {
            return Some(scope.dispatch(start, tx));
        }
        if self.full(&start) {
            self.0[index].closed |= start.barrier();
            start.reject(tx, "Shell response barrier queue full");
        } else {
            self.0[index].pending.push_back(start);
        }
        None
    }

    fn full(&self, start: &Start) -> bool {
        let limits = SchedulerConfig::default();
        let mut bytes = approximate_tool_bytes(&start.invoke, limits.queued_bytes_limit);
        for (i, queued) in self.0.iter().flat_map(|s| &s.pending).enumerate() {
            if i + 1 >= limits.total_limit {
                return true;
            }
            bytes = bytes.saturating_add(approximate_tool_bytes(
                &queued.invoke,
                limits.queued_bytes_limit,
            ));
        }
        bytes > limits.queued_bytes_limit
    }

    /// Cancel parked work immediately, poisoning only a canceled barrier's
    /// suffix.
    pub(crate) fn cancel(&mut self, id: &ToolCallId, tx: &Output) -> bool {
        for scope in &mut self.0 {
            if let Some(index) = scope.pending.iter().position(|s| &s.invoke.call_id == id) {
                let start = scope.pending.remove(index).expect("parked call");
                if start.barrier() {
                    scope.close_from(index, tx);
                }
                start.report_cancelled(tx);
                return true;
            }
        }
        false
    }

    /// Prevent a dequeued acquisition from registering after locking is
    /// disabled.
    pub(crate) fn revoke_barriers(&self) {
        for scope in &self.0 {
            scope.revoke_barrier();
        }
    }

    /// Retire response scopes and return parked starts for terminal reporting.
    pub(crate) fn retire(&mut self, agent: &AgentId) -> Vec<Start> {
        let mut parked = Vec::new();
        self.0.retain_mut(|scope| {
            if &scope.agent != agent {
                return true;
            }
            scope.revoke_barrier();
            parked.extend(scope.pending.drain(..));
            false
        });
        parked
    }

    /// Select all runnable calls; a barrier is always selected alone in its
    /// scope.
    pub(crate) fn drain(&mut self, cwd: &CwdState, tx: &Output) -> Vec<(Start, Output)> {
        let mut ready = Vec::new();
        self.0.retain_mut(|scope| {
            scope.settle(cwd, tx);
            while scope
                .pending
                .front()
                .is_some_and(|s| scope.ready(s.barrier()))
            {
                let start = scope.pending.pop_front().expect("ready front");
                ready.push(scope.dispatch(start, tx));
            }
            scope.current || !scope.running.is_empty() || !scope.pending.is_empty()
        });
        ready
    }
}
